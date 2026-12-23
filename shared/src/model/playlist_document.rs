use crate::{
    model::{
        info_doc_utils::InfoDocUtils, LiveStreamProperties, SeriesStreamProperties, StreamProperties,
        VideoStreamProperties, XtreamCluster, XtreamEmptyDoc, XtreamInfoDocument, XtreamMappingFlags,
        XtreamMappingOptions, XtreamPlaylistItem, XtreamSeriesInfoData, XtreamSeriesInfoDoc, XtreamVideoInfoData,
        XtreamVideoInfoDoc, XtreamVideoMovieData,
    },
    utils::{
        arc_str_null_is_none_serde, arc_str_option_null_if_empty_serde, arc_str_option_serde, arc_str_serde,
        arc_str_vec_serde, resolve_container_extension_with_ledger, Internable,
    },
};
use indexmap::IndexMap;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::sync::Arc;

fn default_as_live() -> Arc<str> { "live".intern() }

fn default_as_movie() -> Arc<str> { "movie".intern() }

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct XtreamLiveDoc {
    pub num: u32,
    #[serde(with = "arc_str_serde")]
    pub name: Arc<str>,
    #[serde(with = "arc_str_serde")]
    pub stream_type: Arc<str>,
    pub stream_id: u32,
    #[serde(with = "arc_str_serde")]
    pub stream_icon: Arc<str>,
    #[serde(with = "arc_str_serde")]
    pub epg_channel_id: Arc<str>,
    #[serde(with = "arc_str_serde")]
    pub added: Arc<str>,
    pub is_adult: i32,
    #[serde(with = "arc_str_serde")]
    pub category_id: Arc<str>,
    pub category_ids: Vec<u32>,
    #[serde(default, with = "arc_str_option_null_if_empty_serde")]
    pub custom_sid: Option<Arc<str>>,
    pub tv_archive: i32,
    #[serde(with = "arc_str_serde")]
    pub direct_source: Arc<str>,
    pub tv_archive_duration: i32,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct XtreamVideoDoc {
    pub num: u32,
    #[serde(with = "arc_str_serde")]
    pub name: Arc<str>,
    #[serde(with = "arc_str_serde")]
    pub stream_type: Arc<str>,
    pub stream_id: u32,
    #[serde(with = "arc_str_serde")]
    pub stream_icon: Arc<str>,
    #[serde(with = "arc_str_serde")]
    pub rating: Arc<str>,
    pub rating_5based: f64,
    #[serde(with = "arc_str_serde")]
    pub tmdb: Arc<str>,
    #[serde(with = "arc_str_serde")]
    pub trailer: Arc<str>,
    #[serde(with = "arc_str_serde")]
    pub added: Arc<str>,
    pub is_adult: i32,
    #[serde(with = "arc_str_serde")]
    pub category_id: Arc<str>,
    pub category_ids: Vec<u32>,
    #[serde(with = "arc_str_null_is_none_serde")]
    pub container_extension: Arc<str>,
    #[serde(default, with = "arc_str_option_null_if_empty_serde")]
    pub custom_sid: Option<Arc<str>>,
    #[serde(with = "arc_str_serde")]
    pub direct_source: Arc<str>,
    #[serde(default, with = "arc_str_option_serde", skip_serializing_if = "Option::is_none")]
    pub year: Option<Arc<str>>,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct XtreamSeriesDoc {
    pub num: u32,
    #[serde(with = "arc_str_serde")]
    pub name: Arc<str>,
    pub series_id: u32,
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
    pub youtube_trailer: Arc<str>,
    #[serde(with = "arc_str_serde")]
    pub tmdb: Arc<str>,
    #[serde(with = "arc_str_serde")]
    pub episode_runtime: Arc<str>,
    #[serde(with = "arc_str_serde")]
    pub category_id: Arc<str>,
    pub category_ids: Vec<u32>,
}

impl XtreamPlaylistItem {
    pub fn to_info_document(&self, options: &XtreamMappingOptions) -> XtreamInfoDocument {
        if self.has_details() {
            if let Some(doc) = self.additional_properties.as_ref() {
                return doc.to_info_document(
                    options,
                    self.item_type,
                    self.virtual_id,
                    self.category_id,
                    &self.url,
                    options.sampled_container_extension(&self.input_name, self.provider_id),
                    options.default_container_extension(&self.input_name),
                    &self.input_name,
                );
            }
        }
        self.to_info_document_no_props(options)
    }

    /// Normalizes the stored `container_extension` and fills a blank one.
    ///
    /// Providers sometimes omit `container_extension` from `get_vod_streams`, and
    /// `arc_str_default_on_null` collapses a missing or null value to an empty string. Others send a
    /// placeholder (`null`, `~`) or a leading dot (`.mp4`). Clients build the playback URL as
    /// `<stream_id>.<container_extension>`, so an empty or malformed value leaves them with nothing
    /// usable to append. The provider URL still carries the extension, so it is the fallback here, the
    /// same one `create_vod_info_from_item` already applies to its info document.
    ///
    /// A Stalker item has no URL until playback, so both earlier steps miss. The sampled value and the
    /// input's `options.default_container_extension` come from the request-scoped mapping options and are
    /// never written back, so a config change applies to the next response.
    fn container_extension_or_url_fallback(
        &self,
        container_extension: &Arc<str>,
        options: &XtreamMappingOptions,
    ) -> Arc<str> {
        // `resolve_container_extension_with_ledger` rejects placeholders, strips the leading dot that
        // `extract_extension_from_url` yields and ends at the built-in default, so a movie never
        // publishes an empty or malformed extension. The sampled value sits between the item URL and
        // the configured default: the Stalker sampler fills the gap the portal leaves open.
        let sampled = options.sampled_container_extension(&self.input_name, self.provider_id);
        resolve_container_extension_with_ledger(
            container_extension,
            &self.url,
            sampled.map(Arc::as_ref),
            options.default_container_extension(&self.input_name).map(Arc::as_ref),
        )
        .as_ref()
        .intern()
    }

    fn to_info_document_no_props(&self, options: &XtreamMappingOptions) -> XtreamInfoDocument {
        let empty_str = "".intern();
        match self.xtream_cluster {
            XtreamCluster::Live => XtreamInfoDocument::Empty(XtreamEmptyDoc {}),
            XtreamCluster::Video => {
                let stream_icon = self.get_stream_icon(options);
                let replaced_rating = match self.additional_properties.as_ref() {
                    Some(StreamProperties::Video(video)) => options.replaced_rating(video.effective_rating),
                    _ => None,
                };
                let rating =
                    replaced_rating.map_or_else(|| Arc::clone(&empty_str), |r| InfoDocUtils::limited(r).intern());
                XtreamInfoDocument::Video(XtreamVideoInfoDoc {
                    info: XtreamVideoInfoData {
                        kinopoisk_url: Arc::clone(&empty_str),
                        tmdb_id: Arc::clone(&empty_str),
                        name: Arc::clone(&self.title),
                        o_name: Arc::clone(&self.name),
                        cover_big: Arc::clone(&stream_icon),
                        movie_image: Arc::clone(&stream_icon),
                        release_date: Arc::clone(&empty_str),
                        episode_run_time: 0,
                        youtube_trailer: Arc::clone(&empty_str),
                        director: Arc::clone(&empty_str),
                        actors: Arc::clone(&empty_str),
                        cast: Arc::clone(&empty_str),
                        description: Arc::clone(&empty_str),
                        plot: Arc::clone(&empty_str),
                        age: Arc::clone(&empty_str),
                        mpaa_rating: Arc::clone(&empty_str),
                        rating_count_kinopoisk: 0,
                        country: Arc::clone(&empty_str),
                        genre: Arc::clone(&empty_str),
                        backdrop_path: vec![Arc::clone(&stream_icon)],
                        duration_secs: "0".intern(),
                        duration: Arc::clone(&empty_str),
                        video: Value::Array(Vec::new()),
                        audio: Value::Array(Vec::new()),
                        bitrate: 0,
                        rating,
                        runtime: Arc::clone(&empty_str),
                        status: "Released".intern(),
                    },
                    movie_data: XtreamVideoMovieData {
                        stream_id: self.virtual_id.get(),
                        name: Arc::clone(&self.name),
                        added: Arc::clone(&empty_str),
                        category_id: self.category_id.intern(),
                        category_ids: vec![self.category_id],
                        container_extension: self.container_extension_or_url_fallback(&empty_str, options),
                        custom_sid: None,
                        direct_source: Arc::clone(&empty_str),
                    },
                })
            }
            XtreamCluster::Series => {
                let stream_icon = self.get_stream_icon(options);
                let replaced_rating = match self.additional_properties.as_ref() {
                    Some(StreamProperties::Series(series)) => options.replaced_rating(series.effective_rating),
                    _ => None,
                };
                let rating =
                    replaced_rating.map_or_else(|| Arc::clone(&empty_str), |r| InfoDocUtils::limited(r).intern());
                let rating_5based =
                    replaced_rating.map_or_else(|| Arc::clone(&empty_str), |r| InfoDocUtils::limited(r / 2.0).intern());
                XtreamInfoDocument::Series(XtreamSeriesInfoDoc {
                    seasons: Vec::new(),
                    info: XtreamSeriesInfoData {
                        name: Arc::clone(&self.title),
                        cover: Arc::clone(&stream_icon),
                        plot: Arc::clone(&empty_str),
                        cast: Arc::clone(&empty_str),
                        director: Arc::clone(&empty_str),
                        genre: Arc::clone(&empty_str),
                        release_date_alternate: Arc::clone(&empty_str),
                        release_date: Arc::clone(&empty_str),
                        last_modified: Arc::clone(&empty_str),
                        rating,
                        rating_5based,
                        backdrop_path: if stream_icon.is_empty() { vec![] } else { vec![Arc::clone(&stream_icon)] },
                        tmdb: Arc::clone(&empty_str),
                        youtube_trailer: Arc::clone(&empty_str),
                        episode_run_time: empty_str,
                        category_id: self.category_id.intern(),
                        category_ids: vec![self.category_id],
                    },
                    episodes: IndexMap::new(),
                })
            }
        }
    }

    pub fn to_document(&self, options: &XtreamMappingOptions) -> XtreamDocument {
        if let Some(props) = self.additional_properties.as_ref() {
            match props {
                StreamProperties::Live(live) => self.live_to_document(options, live),
                StreamProperties::Video(video) => self.video_to_document(options, video),
                StreamProperties::Series(series) => self.series_to_document(options, series),
                StreamProperties::Episode(_episode) => XtreamDocument::Episode(XtreamEmptyDoc::default()),
            }
        } else {
            self.to_document_no_props(options)
        }
    }

    // Clippy's method-path suggestion for `.intern()` names the private
    // `utils::string_interner` module and does not compile; closures are kept.
    #[allow(clippy::redundant_closure_for_method_calls)]
    fn series_to_document(&self, options: &XtreamMappingOptions, series: &SeriesStreamProperties) -> XtreamDocument {
        let empty_str = "".intern();
        let replaced_rating = options.replaced_rating(series.effective_rating);
        XtreamDocument::Series(XtreamSeriesDoc {
            num: self.channel_no,
            name: self.title.clone(),
            series_id: self.virtual_id.get(),
            cover: self.get_stream_resource(options, &series.cover, "cover"),
            plot: series.plot.clone().unwrap_or_else(|| Arc::clone(&empty_str)),
            cast: series.cast.clone(),
            director: series.director.clone(),
            genre: series.genre.clone().unwrap_or_else(|| Arc::clone(&empty_str)),
            release_date: series.release_date.clone().unwrap_or_else(|| Arc::clone(&empty_str)),
            release_date_alternate: series.release_date.clone().unwrap_or_else(|| Arc::clone(&empty_str)),
            last_modified: series.last_modified.clone().unwrap_or_else(|| Arc::clone(&empty_str)),
            rating: replaced_rating
                .map_or_else(|| InfoDocUtils::limited(series.rating).intern(), |r| InfoDocUtils::limited(r).intern()),
            rating_5based: replaced_rating.map_or_else(
                || InfoDocUtils::limited(series.rating_5based).intern(),
                |r| InfoDocUtils::limited(r / 2.0).intern(),
            ),
            backdrop_path: series.backdrop_path.as_ref().map_or_else(
                || {
                    let res_url = self.get_stream_resource(options, &series.cover, "cover");
                    if res_url.is_empty() {
                        vec![]
                    } else {
                        vec![res_url]
                    }
                },
                |b| {
                    b.iter()
                        .enumerate()
                        .map(|(idx, p)| {
                            options
                                .get_bd_path_resource_url(
                                    XtreamCluster::Series,
                                    self.item_type,
                                    self.virtual_id,
                                    p,
                                    "",
                                    idx,
                                )
                                .intern()
                        })
                        .collect()
                },
            ),
            youtube_trailer: series.youtube_trailer.clone(),
            tmdb: series.tmdb.map_or_else(|| Arc::clone(&empty_str), |v| v.intern()),
            episode_runtime: series.episode_run_time.clone().unwrap_or(empty_str),
            category_id: self.category_id.intern(),
            category_ids: vec![self.category_id],
        })
    }

    // Clippy's method-path suggestion for `.intern()` names the private
    // `utils::string_interner` module and does not compile; closures are kept.
    #[allow(clippy::redundant_closure_for_method_calls)]
    fn video_to_document(&self, options: &XtreamMappingOptions, video: &VideoStreamProperties) -> XtreamDocument {
        let stream_icon = self.get_stream_icon(options);
        let empty_str = "".intern();
        let ratings = video.listing_ratings(options.replace_rating);
        XtreamDocument::Video(XtreamVideoDoc {
            num: self.channel_no,
            name: self.title.clone(),
            stream_type: video.stream_type.clone().unwrap_or_else(default_as_movie),
            stream_id: self.virtual_id.get(),
            stream_icon,
            rating: ratings.out_of_ten().map_or_else(|| Arc::clone(&empty_str), |r| InfoDocUtils::limited(r).intern()),
            rating_5based: ratings.out_of_five().unwrap_or_default(),
            tmdb: video.tmdb.map_or_else(|| Arc::clone(&empty_str), |v| v.intern()),
            trailer: video.trailer.clone().unwrap_or_else(|| Arc::clone(&empty_str)),
            added: video.added.clone(),
            is_adult: video.is_adult,
            category_id: self.category_id.intern(),
            category_ids: vec![self.category_id],
            container_extension: self.container_extension_or_url_fallback(&video.container_extension, options),
            custom_sid: video.custom_sid.clone(),
            direct_source: if options.flags.contains(XtreamMappingFlags::SkipVideoDirectSource)
                || options.is_signed_input(&self.input_name)
            {
                empty_str
            } else {
                video.direct_source.clone()
            },
            year: video.effective_year().map(|y| y.intern()),
        })
    }

    fn live_to_document(&self, options: &XtreamMappingOptions, live: &LiveStreamProperties) -> XtreamDocument {
        let stream_icon = self.get_stream_icon(options);
        let empty_str = "".intern();
        XtreamDocument::Live(XtreamLiveDoc {
            num: self.channel_no,
            name: self.title.clone(),
            stream_type: live.stream_type.clone().unwrap_or_else(default_as_live),
            stream_id: self.virtual_id.get(),
            stream_icon,
            epg_channel_id: self.epg_channel_id.clone().unwrap_or_else(|| Arc::clone(&empty_str)),
            added: live.added.clone().unwrap_or_else(|| Arc::clone(&empty_str)),
            is_adult: live.is_adult,
            category_id: self.category_id.intern(),
            category_ids: vec![self.category_id],
            custom_sid: live.custom_sid.clone(),
            tv_archive: live.tv_archive.unwrap_or_default(),
            direct_source: if options.flags.contains(XtreamMappingFlags::SkipLiveDirectSource)
                || options.is_signed_input(&self.input_name)
            {
                empty_str
            } else {
                live.direct_source.clone()
            },
            tv_archive_duration: live.tv_archive_duration.unwrap_or_default(),
        })
    }

    fn to_document_no_props(&self, options: &XtreamMappingOptions) -> XtreamDocument {
        let empty_str = "".intern();
        let zero_str = "0".intern();
        let stream_icon = self.get_stream_icon(options);
        match self.xtream_cluster {
            XtreamCluster::Live => XtreamDocument::Live(XtreamLiveDoc {
                num: self.channel_no,
                name: self.title.clone(),
                stream_type: default_as_live(),
                stream_id: self.virtual_id.get(),
                stream_icon,
                epg_channel_id: self.epg_channel_id.clone().unwrap_or_else(|| Arc::clone(&empty_str)),
                added: Arc::clone(&empty_str),
                is_adult: 0,
                category_id: self.category_id.intern(),
                category_ids: vec![self.category_id],
                custom_sid: None,
                tv_archive: 0,
                direct_source: Arc::clone(&empty_str),
                tv_archive_duration: 0,
            }),
            XtreamCluster::Video => XtreamDocument::Video(XtreamVideoDoc {
                num: self.channel_no,
                name: self.title.clone(),
                stream_type: default_as_movie(),
                stream_id: self.virtual_id.get(),
                stream_icon,
                rating: Arc::clone(&zero_str),
                rating_5based: 0.0,
                tmdb: Arc::clone(&empty_str),
                trailer: Arc::clone(&empty_str),
                added: Arc::clone(&empty_str),
                is_adult: 0,
                category_id: self.category_id.intern(),
                category_ids: vec![self.category_id],
                container_extension: self.container_extension_or_url_fallback(&empty_str, options),
                custom_sid: None,
                direct_source: Arc::clone(&empty_str),
                year: None,
            }),
            XtreamCluster::Series => XtreamDocument::Series(XtreamSeriesDoc {
                num: self.channel_no,
                name: self.title.clone(),
                series_id: self.virtual_id.get(),
                cover: stream_icon.clone(),
                plot: Arc::clone(&empty_str),
                cast: Arc::clone(&empty_str),
                director: Arc::clone(&empty_str),
                genre: Arc::clone(&empty_str),
                release_date: Arc::clone(&empty_str),
                release_date_alternate: Arc::clone(&empty_str),
                last_modified: Arc::clone(&empty_str),
                rating: Arc::clone(&zero_str),
                rating_5based: Arc::clone(&zero_str),
                backdrop_path: if stream_icon.is_empty() { vec![] } else { vec![Arc::clone(&stream_icon)] },
                youtube_trailer: Arc::clone(&empty_str),
                tmdb: empty_str,
                episode_runtime: zero_str,
                category_id: self.category_id.intern(),
                category_ids: vec![self.category_id],
            }),
        }
    }

    fn get_stream_icon(&self, options: &XtreamMappingOptions) -> Arc<str> {
        self.listing_icon().map_or_else(|| "".intern(), |icon| icon.url_for(options).intern())
    }

    fn get_stream_resource(
        &self,
        options: &XtreamMappingOptions,
        resource_url: &str,
        resource_field: &str,
    ) -> Arc<str> {
        options
            .get_resource_url(self.xtream_cluster, self.item_type, self.virtual_id, resource_url, resource_field)
            .intern()
    }
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
#[serde(untagged)]
pub enum XtreamDocument {
    Live(XtreamLiveDoc),
    Video(XtreamVideoDoc),
    Series(XtreamSeriesDoc),
    Episode(XtreamEmptyDoc),
}

impl XtreamDocument {
    pub fn set_live_archive_days(&mut self, days: u16) {
        if let Self::Live(live) = self {
            live.tv_archive = i32::from(days > 0);
            live.tv_archive_duration = i32::from(days);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{
        PlaylistEntry, PlaylistItemType, PlaylistItemTypeSet, SeriesStreamDetailProperties,
        SeriesStreamDetailSeasonProperties, SeriesStreamProperties, VideoStreamDetailProperties, VideoStreamProperties,
        VirtualId,
    };

    fn sample_options() -> XtreamMappingOptions {
        XtreamMappingOptions {
            flags: XtreamMappingFlags::RewriteResourceUrl.into(),
            force_redirect: None,
            reverse_item_types: PlaylistItemTypeSet::empty(),
            resource_proxy_item_types: PlaylistItemTypeSet::empty(),
            username: "user".to_string(),
            password: "pass".to_string(),
            base_url: "http://proxy.example".to_string(),
            web_ui_request: false,
            encrypt_secret: [0u8; 16],
            resource_host_policies: Arc::default(),
            sampled_container_extensions: Arc::default(),
            default_container_extensions: Arc::default(),
            replace_rating: false,
            signed_inputs: Arc::default(),
        }
    }

    fn video_item(url: &str, properties: Option<StreamProperties>) -> XtreamPlaylistItem {
        XtreamPlaylistItem {
            virtual_id: VirtualId::new(4711),
            provider_id: 813_563,
            name: "Test".intern(),
            logo: "".intern(),
            logo_small: "".intern(),
            group: "".intern(),
            title: "Test".intern(),
            parent_code: "".intern(),
            rec: "".intern(),
            url: Arc::<str>::from(url),
            epg_channel_id: None,
            xtream_cluster: XtreamCluster::Video,
            additional_properties: properties,
            item_type: PlaylistItemType::Video,
            category_id: 0,
            input_name: "provider".intern(),
            channel_no: 1,
            source_ordinal: 0,
            input_stream_id: "813563".intern(),
            upstream_user_agent: None,
            input_url: "".intern(),
        }
    }

    fn video_properties(container_extension: &str, with_details: bool) -> StreamProperties {
        StreamProperties::Video(Box::new(VideoStreamProperties {
            name: "Test".intern(),
            stream_id: 813_563,
            container_extension: container_extension.intern(),
            details: with_details.then(VideoStreamDetailProperties::default),
            ..VideoStreamProperties::default()
        }))
    }

    fn options_with_default(input_name: &str, extension: &str) -> XtreamMappingOptions {
        let mut options = sample_options();
        let mut defaults = std::collections::HashMap::new();
        defaults.insert(Arc::<str>::from(input_name), Arc::<str>::from(extension));
        options.default_container_extensions = Arc::new(defaults);
        options
    }

    fn video_doc_extension(item: &XtreamPlaylistItem) -> Arc<str> {
        let XtreamDocument::Video(doc) = item.to_document(&sample_options()) else {
            panic!("expected a video document");
        };
        doc.container_extension
    }

    fn video_doc_extension_with(item: &XtreamPlaylistItem, options: &XtreamMappingOptions) -> Arc<str> {
        let XtreamDocument::Video(doc) = item.to_document(options) else {
            panic!("expected a video document");
        };
        doc.container_extension
    }

    fn video_info_doc_extension_with(item: &XtreamPlaylistItem, options: &XtreamMappingOptions) -> Arc<str> {
        let XtreamInfoDocument::Video(doc) = item.to_info_document(options) else {
            panic!("expected a video info document");
        };
        doc.movie_data.container_extension
    }

    fn video_info_doc_extension(item: &XtreamPlaylistItem) -> Arc<str> {
        let XtreamInfoDocument::Video(doc) = item.to_info_document(&sample_options()) else {
            panic!("expected a video info document");
        };
        doc.movie_data.container_extension
    }

    #[test]
    fn signed_input_publishes_no_direct_source() {
        // The viewer always comes back to Tuliprox for a signed input, so neither document may
        // carry the raw provider URL.
        let mut properties = video_properties("mp4", true);
        if let StreamProperties::Video(video) = &mut properties {
            video.direct_source = "http://provider.example/movie/u/p/813563.mp4".intern();
        }
        let item = video_item("http://provider.example/movie/u/p/813563.mp4", Some(properties));

        let XtreamDocument::Video(doc) = item.to_document(&sample_options()) else {
            panic!("expected a video document");
        };
        assert_eq!(doc.direct_source.as_ref(), "http://provider.example/movie/u/p/813563.mp4");

        let mut signed_options = sample_options();
        signed_options.signed_inputs = Arc::new(std::collections::HashSet::from(["provider".intern()]));
        let XtreamDocument::Video(doc) = item.to_document(&signed_options) else {
            panic!("expected a video document");
        };
        assert_eq!(doc.direct_source.as_ref(), "");

        let XtreamInfoDocument::Video(info) = item.to_info_document(&signed_options) else {
            panic!("expected a video info document");
        };
        assert_eq!(info.movie_data.direct_source.as_ref(), "");
    }

    #[test]
    fn live_document_archive_is_zero_after_catchup_switch_off() {
        use crate::model::{CatchupProperties, FieldSet, HeaderField, LiveStreamProperties, PlaylistItemHeader};

        fn make_item(properties: StreamProperties) -> XtreamPlaylistItem {
            XtreamPlaylistItem {
                virtual_id: VirtualId::new(4711),
                provider_id: 813_563,
                name: "Test".intern(),
                logo: "".intern(),
                logo_small: "".intern(),
                group: "".intern(),
                title: "Test".intern(),
                parent_code: "".intern(),
                rec: "".intern(),
                url: "http://provider.example/live/813563.ts".intern(),
                epg_channel_id: None,
                xtream_cluster: XtreamCluster::Live,
                additional_properties: Some(properties),
                item_type: PlaylistItemType::Live,
                category_id: 0,
                input_name: "provider".intern(),
                channel_no: 1,
                source_ordinal: 0,
                input_stream_id: "813563".intern(),
                upstream_user_agent: None,
                input_url: "".intern(),
            }
        }

        fn archive_of(item: &XtreamPlaylistItem) -> (i32, i32) {
            let XtreamDocument::Live(doc) = item.to_document(&sample_options()) else {
                panic!("expected a live document");
            };
            (doc.tv_archive, doc.tv_archive_duration)
        }

        let mut header = PlaylistItemHeader {
            item_type: PlaylistItemType::Live,
            additional_properties: Some(StreamProperties::Live(Box::new(LiveStreamProperties {
                tv_archive: Some(1),
                tv_archive_duration: Some(7),
                catchup: Some(CatchupProperties {
                    mode: Some("append".intern()),
                    days: Some("7".intern()),
                    ..CatchupProperties::default()
                }),
                ..LiveStreamProperties::default()
            }))),
            ..Default::default()
        };
        let before_props = header.additional_properties.clone().expect("live properties before switch-off");
        assert_eq!(archive_of(&make_item(before_props)), (1, 7));

        assert!(header.set(HeaderField::Catchup, "0"));
        let after_props = header.additional_properties.clone().expect("live properties after switch-off");
        assert_eq!(archive_of(&make_item(after_props.clone())), (0, 0));
        let StreamProperties::Live(after_live) = &after_props else {
            panic!("expected live properties after switch-off");
        };
        assert!(after_live.catchup_disabled);
    }

    #[test]
    fn blank_container_extension_falls_back_to_the_url_extension() {
        let item = video_item("http://provider.example/movie/u/p/813563.mkv", Some(video_properties("", false)));
        assert_eq!(video_doc_extension(&item).as_ref(), "mkv");
    }

    #[test]
    fn provider_container_extension_wins_over_the_url_extension() {
        let item = video_item("http://provider.example/movie/u/p/813563.mkv", Some(video_properties("mp4", false)));
        assert_eq!(video_doc_extension(&item).as_ref(), "mp4");
    }

    #[test]
    fn blank_container_extension_falls_back_to_the_builtin_default() {
        let item = video_item("http://provider.example/movie/u/p/813563", Some(video_properties("", false)));
        assert_eq!(video_doc_extension(&item).as_ref(), crate::defaults::DEFAULT_CONTAINER_EXTENSION);
    }

    #[test]
    fn url_fallback_applies_when_the_item_carries_no_properties() {
        let item = video_item("http://provider.example/movie/u/p/813563.mkv", None);
        assert_eq!(video_doc_extension(&item).as_ref(), "mkv");
    }

    #[test]
    fn url_fallback_applies_to_the_resolved_info_document() {
        let item = video_item("http://provider.example/movie/u/p/813563.mkv", Some(video_properties("", true)));
        assert!(item.has_details(), "the resolved info branch needs details");
        assert_eq!(video_info_doc_extension(&item).as_ref(), "mkv");
    }

    #[test]
    fn url_fallback_applies_to_the_playlist_entry_info_document() {
        // The provider path serves a document straight from cached details, without passing through
        // `XtreamPlaylistItem::to_info_document`, so the resolution must live inside the document builder.
        let item = video_item("http://provider.example/movie/u/p/813563.mkv", Some(video_properties("", true)));
        let Some(XtreamInfoDocument::Video(doc)) = item.get_resolved_info_document(&sample_options()) else {
            panic!("expected a video info document");
        };
        assert_eq!(doc.movie_data.container_extension.as_ref(), "mkv");
    }

    #[test]
    fn placeholder_info_extension_falls_back_to_the_url() {
        for placeholder in ["null", "~", "."] {
            let item =
                video_item("http://provider.example/movie/u/p/813563.mkv", Some(video_properties(placeholder, true)));
            assert_eq!(video_info_doc_extension(&item).as_ref(), "mkv", "placeholder: {placeholder}");
        }
    }

    #[test]
    fn url_fallback_applies_to_the_info_document_without_properties() {
        let item = video_item("http://provider.example/movie/u/p/813563.mkv", None);
        assert_eq!(video_info_doc_extension(&item).as_ref(), "mkv");
    }

    #[test]
    fn configured_default_fills_a_blank_video_extension() {
        let item = video_item("", Some(video_properties("", false)));
        assert_eq!(video_doc_extension_with(&item, &options_with_default("provider", "mp4")).as_ref(), "mp4");
    }

    #[test]
    fn configured_default_fills_a_blank_video_info_extension() {
        let item = video_item("", Some(video_properties("", true)));
        assert_eq!(video_info_doc_extension_with(&item, &options_with_default("provider", "mp4")).as_ref(), "mp4");
    }

    #[test]
    fn configured_default_applies_to_the_info_document_without_properties() {
        let item = video_item("", None);
        assert_eq!(video_info_doc_extension_with(&item, &options_with_default("provider", "mp4")).as_ref(), "mp4");
    }

    #[test]
    fn provider_and_url_still_win_over_the_configured_default() {
        let provider = video_item("", Some(video_properties("mkv", false)));
        assert_eq!(video_doc_extension_with(&provider, &options_with_default("provider", "mp4")).as_ref(), "mkv");

        let url = video_item("http://provider.example/movie/u/p/813563.avi", Some(video_properties("", false)));
        assert_eq!(video_doc_extension_with(&url, &options_with_default("provider", "mp4")).as_ref(), "avi");
    }

    /// Mapping options carrying one input's sampled extensions, as a request snapshots them.
    fn options_with_sampled(input_name: &str, extension: &str, configured: Option<&str>) -> XtreamMappingOptions {
        let mut options =
            configured.map_or_else(sample_options, |configured| options_with_default(input_name, configured));
        options.sampled_container_extensions = Arc::new(std::collections::HashMap::from([(
            Arc::<str>::from(input_name),
            Arc::new(std::collections::HashMap::from([(813_563, Arc::<str>::from(extension))])),
        )]));
        options
    }

    #[test]
    fn a_sampled_extension_fills_a_blank_video_extension_before_the_configured_default() {
        let mut item = video_item("", Some(video_properties("", false)));
        item.input_name = "provider".intern();

        assert_eq!(
            video_doc_extension_with(&item, &options_with_sampled("provider", "mkv", Some("mp4"))).as_ref(),
            "mkv"
        );
        assert_eq!(
            video_info_doc_extension_with(&item, &options_with_sampled("provider", "mkv", Some("mp4"))).as_ref(),
            "mkv"
        );

        // A URL extension still wins, because the sampler never samples an item that states one.
        item.url = Arc::<str>::from("http://provider.example/movie/u/p/813563.avi");
        assert_eq!(
            video_doc_extension_with(&item, &options_with_sampled("provider", "mkv", Some("mp4"))).as_ref(),
            "avi"
        );

        // Without a sampled value delivery keeps the configured default.
        item.url = "".intern();
        assert_eq!(video_doc_extension_with(&item, &options_with_default("provider", "mp4")).as_ref(), "mp4");
    }

    #[test]
    fn a_sampled_extension_applies_to_info_document_when_item_has_details() {
        let mut item = video_item("", Some(video_properties("", true)));
        item.input_name = "provider".intern();
        assert!(item.has_details());

        let options = options_with_sampled("provider", "mkv", Some("mp4"));
        assert_eq!(video_doc_extension_with(&item, &options).as_ref(), "mkv");
        assert_eq!(
            video_info_doc_extension_with(&item, &options).as_ref(),
            "mkv",
            "info document for an item with details must also publish the sampled extension"
        );
    }

    #[test]
    fn a_sampled_extension_belongs_to_its_input_and_stream() {
        let mut other_stream = video_item("", Some(video_properties("", false)));
        other_stream.input_name = "provider".intern();
        other_stream.provider_id = 813_564;
        assert_eq!(
            video_doc_extension_with(&other_stream, &options_with_sampled("provider", "mkv", None)).as_ref(),
            crate::defaults::DEFAULT_CONTAINER_EXTENSION,
            "the ledger entry of another stream does not apply"
        );

        let mut other_input = video_item("", Some(video_properties("", false)));
        other_input.input_name = "another-input".intern();
        assert_eq!(
            video_doc_extension_with(&other_input, &options_with_sampled("provider", "mkv", None)).as_ref(),
            crate::defaults::DEFAULT_CONTAINER_EXTENSION,
            "the ledger entry of another input does not apply"
        );
    }

    #[test]
    fn configured_default_of_another_input_does_not_leak() {
        // The item names `provider`; only `other` configured `avi`, so the built-in default answers.
        let item = video_item("", Some(video_properties("", false)));
        assert_eq!(
            video_doc_extension_with(&item, &options_with_default("other", "avi")).as_ref(),
            crate::defaults::DEFAULT_CONTAINER_EXTENSION
        );
    }

    #[test]
    fn live_documents_carry_no_container_extension() {
        let options = options_with_default("provider", "mp4");
        let mut live = video_item("", None);
        live.xtream_cluster = XtreamCluster::Live;
        live.item_type = PlaylistItemType::Live;
        // `XtreamLiveDoc` has no container_extension field, so a configured default cannot leak
        // into live even when the input sets one; the type is the guarantee.
        assert!(matches!(live.to_document(&options), XtreamDocument::Live(_)));
    }

    fn series_item(properties: StreamProperties) -> XtreamPlaylistItem {
        let mut item = video_item("", Some(properties));
        item.xtream_cluster = XtreamCluster::Series;
        item.item_type = PlaylistItemType::SeriesInfo;
        item
    }

    fn series_properties(rating: f64, rating_5based: f64) -> StreamProperties {
        StreamProperties::Series(Box::new(SeriesStreamProperties {
            name: "Test".intern(),
            rating,
            rating_5based,
            details: Some(SeriesStreamDetailProperties::new(None, vec![], None)),
            ..SeriesStreamProperties::default()
        }))
    }

    const POSTER_URL: &str = "media-server://image/emby/media_server/server/item?image_kind=Primary&tag=poster-tag";
    const BACKDROP_0_URL: &str =
        "media-server://image/emby/media_server/server/item?image_kind=Backdrop&tag=backdrop-0&image_index=0";
    const BACKDROP_1_URL: &str =
        "media-server://image/emby/media_server/server/item?image_kind=Backdrop&tag=backdrop-1&image_index=1";
    const SEASON_POSTER_URL: &str =
        "media-server://image/emby/media_server/server/season-1?image_kind=Primary&tag=season-tag";

    fn video_item_with_backdrops(backdrops: Option<Vec<Arc<str>>>) -> XtreamPlaylistItem {
        let properties = StreamProperties::Video(Box::new(VideoStreamProperties {
            name: "Test".intern(),
            stream_icon: POSTER_URL.intern(),
            details: Some(VideoStreamDetailProperties {
                cover_big: Some(POSTER_URL.intern()),
                movie_image: Some(POSTER_URL.intern()),
                backdrop_path: backdrops,
                ..Default::default()
            }),
            ..Default::default()
        }));
        let mut item = video_item("", Some(properties));
        item.logo = POSTER_URL.intern();
        item
    }

    fn season_detail(number: u32, cover: Option<Arc<str>>) -> SeriesStreamDetailSeasonProperties {
        SeriesStreamDetailSeasonProperties {
            name: format!("Season {number}").intern(),
            season_number: number,
            episode_count: 2,
            overview: None,
            air_date: None,
            cover_big: cover.clone(),
            cover,
            cover_tmdb: None,
            duration: None,
        }
    }

    fn series_item_with_backdrops(backdrops: Option<Vec<Arc<str>>>) -> XtreamPlaylistItem {
        let properties = StreamProperties::Series(Box::new(SeriesStreamProperties {
            name: "Test".intern(),
            cover: POSTER_URL.intern(),
            backdrop_path: backdrops,
            details: Some(SeriesStreamDetailProperties {
                year: Some(2024),
                seasons: Some(vec![season_detail(1, Some(SEASON_POSTER_URL.intern())), season_detail(2, None)]),
                episodes: None,
            }),
            ..SeriesStreamProperties::default()
        }));
        let mut item = series_item(properties);
        item.logo = POSTER_URL.intern();
        item
    }

    #[test]
    fn video_info_publishes_stored_backdrops_through_the_resource_proxy() {
        let item = video_item_with_backdrops(Some(vec![BACKDROP_0_URL.intern(), BACKDROP_1_URL.intern()]));

        let XtreamInfoDocument::Video(doc) = item.to_info_document(&sample_options()) else {
            panic!("expected a video info document");
        };

        assert_eq!(
            doc.info.backdrop_path.iter().map(AsRef::as_ref).collect::<Vec<_>>(),
            vec![
                "http://proxy.example/resource/movie/user/pass/4711/nfo_backdrop_path_0",
                "http://proxy.example/resource/movie/user/pass/4711/nfo_backdrop_path_1",
            ]
        );
        assert_eq!(doc.info.cover_big.as_ref(), "http://proxy.example/resource/movie/user/pass/4711/nfo_cover_big");
        assert_eq!(doc.info.movie_image.as_ref(), "http://proxy.example/resource/movie/user/pass/4711/nfo_movie_image");
    }

    #[test]
    fn video_info_without_backdrops_publishes_no_backdrop() {
        let item = video_item_with_backdrops(None);

        let XtreamInfoDocument::Video(doc) = item.to_info_document(&sample_options()) else {
            panic!("expected a video info document");
        };

        assert_eq!(doc.info.backdrop_path, Vec::<Arc<str>>::new());
        assert_eq!(doc.info.cover_big.as_ref(), "http://proxy.example/resource/movie/user/pass/4711/nfo_cover_big");
    }

    #[test]
    fn series_documents_publish_the_same_backdrops_in_order() {
        let item = series_item_with_backdrops(Some(vec![BACKDROP_0_URL.intern(), BACKDROP_1_URL.intern()]));
        let options = sample_options();
        let expected_backdrops = vec![
            Arc::<str>::from("http://proxy.example/resource/series/user/pass/4711/backdrop_path_0"),
            Arc::<str>::from("http://proxy.example/resource/series/user/pass/4711/backdrop_path_1"),
        ];

        let XtreamDocument::Series(listing) = item.to_document(&options) else {
            panic!("expected a series document");
        };
        assert_eq!(listing.backdrop_path, expected_backdrops);
        assert_eq!(listing.cover.as_ref(), "http://proxy.example/resource/series/user/pass/4711/cover");

        let XtreamInfoDocument::Series(doc) = item.to_info_document(&options) else {
            panic!("expected a series info document");
        };
        assert_eq!(doc.info.backdrop_path, expected_backdrops);
        assert_eq!(doc.seasons.len(), 2);
        assert_eq!(
            doc.seasons[0].cover.as_deref(),
            Some("http://proxy.example/resource/series/user/pass/4711/nfo_s_1_cover")
        );
        assert_eq!(
            doc.seasons[0].cover_big.as_deref(),
            Some("http://proxy.example/resource/series/user/pass/4711/nfo_s_1_cover_big")
        );
        assert_eq!(doc.seasons[1].cover, None);
        assert_eq!(doc.seasons[1].cover_big, None);
    }

    #[test]
    fn series_with_declared_empty_backdrops_publishes_no_backdrop() {
        let item = series_item_with_backdrops(Some(Vec::new()));
        let options = sample_options();

        let XtreamDocument::Series(listing) = item.to_document(&options) else {
            panic!("expected a series document");
        };
        assert_eq!(listing.backdrop_path, Vec::<Arc<str>>::new());

        let XtreamInfoDocument::Series(doc) = item.to_info_document(&options) else {
            panic!("expected a series info document");
        };
        assert_eq!(doc.info.backdrop_path, Vec::<Arc<str>>::new());
        assert!(doc.seasons[1].cover.is_none());
    }

    /// The four rating fields added for `IMDb` must not leak into any Xtream document.
    #[test]
    fn new_stream_property_fields_stay_out_of_the_xtream_documents() {
        let options = sample_options();

        let video_plain = video_item("http://provider.example/movie/x.mp4", Some(video_properties("mp4", true)));
        let mut video_props = video_properties("mp4", true);
        if let StreamProperties::Video(video) = &mut video_props {
            video.imdb = Some(6_549_510);
            video.imdb_rating = Some(4.2);
            video.imdb_votes = Some(5_000);
            video.effective_rating = Some(4.2);
        }
        let video_rated = video_item("http://provider.example/movie/x.mp4", Some(video_props));

        let series_plain = series_item(series_properties(6.8, 3.4));
        let mut series_props = series_properties(6.8, 3.4);
        if let StreamProperties::Series(series) = &mut series_props {
            series.imdb = Some(6_549_510);
            series.imdb_rating = Some(4.2);
            series.imdb_votes = Some(5_000);
            series.effective_rating = Some(4.2);
        }
        let series_rated = series_item(series_props);

        let documents = [
            (
                serde_json::to_string(&video_plain.to_document(&options)).expect("video list document"),
                serde_json::to_string(&video_rated.to_document(&options)).expect("rated video list document"),
            ),
            (
                serde_json::to_string(&series_plain.to_document(&options)).expect("series list document"),
                serde_json::to_string(&series_rated.to_document(&options)).expect("rated series list document"),
            ),
            (
                serde_json::to_string(&video_plain.to_info_document(&options)).expect("video info document"),
                serde_json::to_string(&video_rated.to_info_document(&options)).expect("rated video info document"),
            ),
            (
                serde_json::to_string(&series_plain.to_info_document(&options)).expect("series info document"),
                serde_json::to_string(&series_rated.to_info_document(&options)).expect("rated series info document"),
            ),
        ];

        for (plain, rated) in documents {
            assert_eq!(plain, rated, "the new fields must not change the Xtream response");
            for key in ["\"imdb\"", "\"imdb_rating\"", "\"imdb_votes\"", "\"effective_rating\""] {
                assert!(!rated.contains(key), "{key} must not appear in the Xtream response: {rated}");
            }
        }
    }

    #[test]
    fn replace_rating_publishes_the_effective_rating_in_the_list_documents() {
        let options = XtreamMappingOptions { replace_rating: true, ..sample_options() };

        let mut video_props = video_properties("mp4", true);
        if let StreamProperties::Video(video) = &mut video_props {
            video.rating = Some(6.8);
            video.rating_5based = Some(3.4);
            video.imdb_rating = Some(4.2);
            video.effective_rating = Some(4.25);
        }
        let XtreamDocument::Video(video_doc) = video_item("", Some(video_props)).to_document(&options) else {
            panic!("expected a video document");
        };
        assert_eq!(video_doc.rating.as_ref(), "4.25");
        assert!((video_doc.rating_5based - 2.125).abs() < f64::EPSILON);

        let mut series_props = series_properties(6.8, 3.4);
        if let StreamProperties::Series(series) = &mut series_props {
            series.effective_rating = Some(4.25);
        }
        let XtreamDocument::Series(series_doc) = series_item(series_props).to_document(&options) else {
            panic!("expected a series document");
        };
        assert_eq!(series_doc.rating.as_ref(), "4.25");
        assert_eq!(series_doc.rating_5based.as_ref(), "2.12");
    }

    #[test]
    fn replace_rating_publishes_the_effective_rating_in_the_info_documents() {
        let options = XtreamMappingOptions { replace_rating: true, ..sample_options() };

        let mut video_props = video_properties("mp4", true);
        if let StreamProperties::Video(video) = &mut video_props {
            video.rating = Some(6.8);
            video.effective_rating = Some(4.2);
        }
        let XtreamInfoDocument::Video(video_doc) = video_item("", Some(video_props)).to_info_document(&options) else {
            panic!("expected a video info document");
        };
        assert_eq!(video_doc.info.rating.as_ref(), "4.2");

        let mut series_props = series_properties(6.8, 3.4);
        if let StreamProperties::Series(series) = &mut series_props {
            series.effective_rating = Some(4.2);
        }
        let XtreamInfoDocument::Series(series_doc) = series_item(series_props).to_info_document(&options) else {
            panic!("expected a series info document");
        };
        assert_eq!(series_doc.info.rating.as_ref(), "4.2");
        assert_eq!(series_doc.info.rating_5based.as_ref(), "2.1");
    }

    #[test]
    fn replace_rating_publishes_the_effective_rating_in_info_documents_without_details() {
        let options_on = XtreamMappingOptions { replace_rating: true, ..sample_options() };
        let options_off =
            XtreamMappingOptions { replace_rating: false, signed_inputs: Arc::default(), ..sample_options() };

        let mut video_props = video_properties("mp4", false);
        if let StreamProperties::Video(video) = &mut video_props {
            video.rating = Some(6.8);
            video.effective_rating = Some(4.2);
        }
        let video = video_item("", Some(video_props));

        let XtreamInfoDocument::Video(doc_on) = video.to_info_document(&options_on) else {
            panic!("expected a video info document");
        };
        assert_eq!(doc_on.info.rating.as_ref(), "4.2");

        let XtreamInfoDocument::Video(doc_off) = video.to_info_document(&options_off) else {
            panic!("expected a video info document");
        };
        assert_eq!(doc_off.info.rating.as_ref(), "");

        let plain_video = video_item("", Some(video_properties("mp4", false)));
        let XtreamInfoDocument::Video(doc_plain) = plain_video.to_info_document(&options_off) else {
            panic!("expected a video info document");
        };
        assert_eq!(
            serde_json::to_string(&doc_off).unwrap(),
            serde_json::to_string(&doc_plain).unwrap(),
            "replace off must produce unchanged output"
        );

        let mut series_props = series_properties(6.8, 3.4);
        if let StreamProperties::Series(series) = &mut series_props {
            series.details = None;
            series.effective_rating = Some(4.2);
        }
        let series = series_item(series_props);

        let XtreamInfoDocument::Series(series_doc_on) = series.to_info_document(&options_on) else {
            panic!("expected a series info document");
        };
        assert_eq!(series_doc_on.info.rating.as_ref(), "4.2");
        assert_eq!(series_doc_on.info.rating_5based.as_ref(), "2.1");

        let XtreamInfoDocument::Series(series_doc_off) = series.to_info_document(&options_off) else {
            panic!("expected a series info document");
        };
        assert_eq!(series_doc_off.info.rating.as_ref(), "");
        assert_eq!(series_doc_off.info.rating_5based.as_ref(), "");

        let mut plain_series_props = series_properties(6.8, 3.4);
        if let StreamProperties::Series(series) = &mut plain_series_props {
            series.details = None;
        }
        let plain_series = series_item(plain_series_props);
        let XtreamInfoDocument::Series(series_doc_plain) = plain_series.to_info_document(&options_off) else {
            panic!("expected a series info document");
        };
        assert_eq!(
            serde_json::to_string(&series_doc_off).unwrap(),
            serde_json::to_string(&series_doc_plain).unwrap(),
            "replace off must produce unchanged output"
        );
    }

    #[test]
    fn replace_rating_without_an_effective_rating_keeps_the_provider_values() {
        let options = XtreamMappingOptions { replace_rating: true, ..sample_options() };

        let mut video_props = video_properties("mp4", true);
        if let StreamProperties::Video(video) = &mut video_props {
            video.rating = Some(6.8);
            video.rating_5based = Some(3.4);
        }
        let XtreamDocument::Video(video_doc) = video_item("", Some(video_props)).to_document(&options) else {
            panic!("expected a video document");
        };
        assert_eq!(video_doc.rating.as_ref(), "6.8");
        assert!((video_doc.rating_5based - 3.4).abs() < f64::EPSILON);

        let XtreamInfoDocument::Series(series_doc) =
            series_item(series_properties(6.8, 3.4)).to_info_document(&options)
        else {
            panic!("expected a series info document");
        };
        assert_eq!(series_doc.info.rating.as_ref(), "6.8");
        assert_eq!(series_doc.info.rating_5based.as_ref(), "3.4");
    }

    #[test]
    fn media_server_movie_logo_becomes_a_resource_proxy_stream_icon() {
        let mut item = video_item("media-server://plex/server/14692", Some(video_properties("mp4", false)));
        item.logo =
            "media-server://image/plex/plex/server/14692?image_path=%2Flibrary%2Fmetadata%2F14692%2Fthumb".intern();

        let XtreamDocument::Video(doc) = item.to_document(&sample_options()) else {
            panic!("expected a video document");
        };

        assert!(doc.stream_icon.starts_with("http://proxy.example/"), "{}", doc.stream_icon);
        assert!(doc.stream_icon.ends_with("/logo"), "{}", doc.stream_icon);
        assert!(!doc.stream_icon.contains("media-server"), "{}", doc.stream_icon);
    }

    #[test]
    fn vod_list_document_year_matches_acceptance_table() {
        let options = sample_options();
        let make_video = |year: Option<u32>, release_date: Option<&str>| {
            let details = release_date.map(|d| VideoStreamDetailProperties {
                release_date: Some(d.intern()),
                ..VideoStreamDetailProperties::default()
            });
            let props = StreamProperties::Video(Box::new(VideoStreamProperties {
                name: "Test".intern(),
                stream_id: 813_563,
                container_extension: "mp4".intern(),
                year,
                details,
                ..VideoStreamProperties::default()
            }));
            video_item("http://provider.example/movie/u/p/813563.mp4", Some(props))
        };

        // Row 1: provider year 2019, release_date 2020-01-10 -> list "2019", detail "2020-01-10"
        let row1 = make_video(Some(2019), Some("2020-01-10"));
        let doc1: Value = serde_json::to_value(row1.to_document(&options)).expect("doc1 json");
        assert_eq!(doc1.get("year"), Some(&serde_json::json!("2019")));
        let info1: Value = serde_json::to_value(row1.to_info_document(&options)).expect("info1 json");
        assert_eq!(info1["info"]["releasedate"], serde_json::json!("2020-01-10"));

        // Row 2: provider year 2019, release_date absent -> list "2019", detail absent ("")
        let row2_no_details = make_video(Some(2019), None);
        let doc2: Value = serde_json::to_value(row2_no_details.to_document(&options)).expect("doc2 json");
        assert_eq!(doc2.get("year"), Some(&serde_json::json!("2019")));
        let info2: Value = serde_json::to_value(row2_no_details.to_info_document(&options)).expect("info2 json");
        assert_eq!(info2["info"]["releasedate"], serde_json::json!(""));

        // Row 3: provider year absent, release_date 2020-01-10 -> list "2020", detail "2020-01-10"
        let row3 = make_video(None, Some("2020-01-10"));
        let doc3: Value = serde_json::to_value(row3.to_document(&options)).expect("doc3 json");
        assert_eq!(doc3.get("year"), Some(&serde_json::json!("2020")));
        let info3: Value = serde_json::to_value(row3.to_info_document(&options)).expect("info3 json");
        assert_eq!(info3["info"]["releasedate"], serde_json::json!("2020-01-10"));

        // Row 4: provider year absent, release_date absent -> list key omitted, detail absent ("")
        let row4 = make_video(None, None);
        let doc4: Value = serde_json::to_value(row4.to_document(&options)).expect("doc4 json");
        assert_eq!(doc4.get("year"), None);
        let info4: Value = serde_json::to_value(row4.to_info_document(&options)).expect("info4 json");
        assert_eq!(info4["info"]["releasedate"], serde_json::json!(""));
    }

    #[test]
    fn vod_list_document_no_props_and_other_date_formats() {
        let options = sample_options();

        let no_props = video_item("http://provider.example/movie/u/p/813563.mp4", None);
        let doc_no_props: Value = serde_json::to_value(no_props.to_document(&options)).expect("no props json");
        assert_eq!(doc_no_props.get("year"), None);

        let euro_date = video_item(
            "http://provider.example/movie/u/p/813563.mp4",
            Some(StreamProperties::Video(Box::new(VideoStreamProperties {
                name: "Test".intern(),
                details: Some(VideoStreamDetailProperties {
                    release_date: Some("01.05.2024".intern()),
                    ..VideoStreamDetailProperties::default()
                }),
                ..VideoStreamProperties::default()
            }))),
        );
        let doc_euro: Value = serde_json::to_value(euro_date.to_document(&options)).expect("euro date json");
        assert_eq!(doc_euro.get("year"), Some(&serde_json::json!("2024")));

        let series = series_item(series_properties(7.5, 3.75));
        let doc_series: Value = serde_json::to_value(series.to_document(&options)).expect("series json");
        assert_eq!(doc_series.get("year"), None);
    }
}
