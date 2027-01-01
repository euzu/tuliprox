use crate::{
    model::{ConfigProviderDto, ProxyUserStatus},
    utils::{
        arc_str_null_is_none_serde, arc_str_option_null_if_empty_serde, arc_str_option_serde, arc_str_serde,
        arc_str_unique_serde, deserialize_as_string_array, deserialize_json_as_opt_string,
        deserialize_number_from_string, deserialize_number_from_string_or_zero, deserialize_opt_year,
        serialize_json_as_opt_string, AliasGroup,
    },
};
use serde::{ser::SerializeMap, Deserialize, Deserializer, Serialize, Serializer};
use serde_json::Value;
use std::{collections::BTreeMap, fmt, sync::Arc};

const VIDEO_INFO_ALIAS_GROUPS: &[AliasGroup] = &[
    AliasGroup { canonical: "tmdb_id", aliases: &["tmdb"] },
    AliasGroup { canonical: "releasedate", aliases: &["release_date", "releaseDate"] },
];

const SERIES_INFO_ALIAS_GROUPS: &[AliasGroup] = &[
    AliasGroup { canonical: "tmdb", aliases: &["tmdb_id"] },
    AliasGroup { canonical: "release_date", aliases: &["releaseDate", "releasedate"] },
];

const AIR_DATE_ALIAS_GROUPS: &[AliasGroup] =
    &[AliasGroup { canonical: "air_date", aliases: &["release_date", "releaseDate", "releasedate"] }];

const EPISODE_INFO_ALIAS_GROUPS: &[AliasGroup] = &[
    AliasGroup { canonical: "air_date", aliases: &["release_date", "releaseDate", "releasedate"] },
    // Some panels name the picture of an episode only like the one of a season.
    AliasGroup { canonical: "movie_image", aliases: &["cover_big"] },
];

#[derive(Serialize, Deserialize, Debug, Default, Clone, PartialEq)]
pub struct XtreamLoginInfo {
    pub status: Option<ProxyUserStatus>,
    pub exp_date: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_connections: Option<u16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_connections: Option<u32>,
}

impl XtreamLoginInfo {
    /// Whether the login told nothing about the account.
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.status.is_none()
            && self.exp_date.is_none()
            && self.max_connections.is_none()
            && self.active_connections.is_none()
    }
}

#[derive(Serialize, Deserialize, Default, Clone, PartialEq)]
pub struct XtreamLoginRequest {
    pub url: String,
    pub username: String,
    pub password: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub providers: Option<Vec<ConfigProviderDto>>,
}

impl fmt::Debug for XtreamLoginRequest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("XtreamLoginRequest")
            .field("url", &self.url)
            .field("username", &"***")
            .field("password", &"***")
            .finish()
    }
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct XtreamVideoInfoMovieData {
    #[serde(default, with = "arc_str_unique_serde")]
    pub name: Arc<str>,
    #[serde(default, deserialize_with = "deserialize_number_from_string_or_zero")]
    pub category_id: u32,
    #[serde(default, deserialize_with = "deserialize_number_from_string_or_zero")]
    pub stream_id: u32,
    #[serde(default, with = "arc_str_unique_serde")]
    pub direct_source: Arc<str>,
    #[serde(default, with = "arc_str_option_null_if_empty_serde")]
    pub custom_sid: Option<Arc<str>>,
    #[serde(default, with = "arc_str_serde")]
    pub added: Arc<str>,
    #[serde(default, with = "arc_str_null_is_none_serde")]
    pub container_extension: Arc<str>,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
#[serde(remote = "Self")]
pub struct XtreamVideoInfoInfo {
    #[serde(default, with = "arc_str_option_serde")]
    pub kinopoisk_url: Option<Arc<str>>,
    #[serde(default, with = "arc_str_serde")]
    pub tmdb_id: Arc<str>, // is in get_vod_streams
    #[serde(default, with = "arc_str_unique_serde")]
    pub name: Arc<str>, // is in get_vod_streams
    #[serde(default, with = "arc_str_option_serde")]
    pub o_name: Option<Arc<str>>,
    #[serde(default, with = "arc_str_option_serde")]
    pub cover_big: Option<Arc<str>>,
    #[serde(default, with = "arc_str_option_serde")]
    pub movie_image: Option<Arc<str>>,
    #[serde(default, with = "arc_str_option_serde")]
    pub releasedate: Option<Arc<str>>,
    #[serde(default, deserialize_with = "deserialize_number_from_string")]
    pub episode_run_time: Option<u32>,
    #[serde(default, with = "arc_str_option_serde")]
    pub youtube_trailer: Option<Arc<str>>,
    #[serde(default, with = "arc_str_option_serde")]
    pub director: Option<Arc<str>>,
    #[serde(default, with = "arc_str_option_serde")]
    pub actors: Option<Arc<str>>,
    #[serde(default, with = "arc_str_option_serde")]
    pub cast: Option<Arc<str>>,
    #[serde(default, with = "arc_str_option_serde")]
    pub description: Option<Arc<str>>,
    #[serde(default, with = "arc_str_option_serde")]
    pub plot: Option<Arc<str>>,
    #[serde(default, with = "arc_str_option_serde")]
    pub age: Option<Arc<str>>,
    #[serde(default, with = "arc_str_option_serde")]
    pub mpaa_rating: Option<Arc<str>>,
    #[serde(default)]
    pub rating_count_kinopoisk: u32,
    #[serde(default, with = "arc_str_option_serde")]
    pub country: Option<Arc<str>>,
    #[serde(default, with = "arc_str_option_serde")]
    pub genre: Option<Arc<str>>,
    #[serde(default, deserialize_with = "deserialize_as_string_array")]
    pub backdrop_path: Option<Vec<Arc<str>>>,
    #[serde(default, with = "arc_str_option_serde")]
    pub duration_secs: Option<Arc<str>>,
    #[serde(default, with = "arc_str_option_serde")]
    pub duration: Option<Arc<str>>,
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
    #[serde(default)]
    pub bitrate: u32,
    #[serde(default, with = "arc_str_option_serde")]
    pub runtime: Option<Arc<str>>,
    #[serde(default, with = "arc_str_option_serde")]
    pub status: Option<Arc<str>>,
    #[serde(default, deserialize_with = "deserialize_opt_year")]
    pub year: Option<u32>,
}

crate::impl_coalesced_serde!(XtreamVideoInfoInfo, VIDEO_INFO_ALIAS_GROUPS);

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct XtreamVideoInfo {
    pub info: XtreamVideoInfoInfo,
    pub movie_data: XtreamVideoInfoMovieData,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(remote = "Self")]
pub struct XtreamSeriesInfoSeason {
    #[serde(default, with = "arc_str_serde")]
    pub air_date: Arc<str>,
    #[serde(default, deserialize_with = "deserialize_number_from_string_or_zero")]
    pub episode_count: u32,
    #[serde(default, deserialize_with = "deserialize_number_from_string_or_zero")]
    pub id: u32,
    #[serde(default, with = "arc_str_serde")]
    pub name: Arc<str>,
    #[serde(default, with = "arc_str_serde")]
    pub overview: Arc<str>,
    #[serde(default, deserialize_with = "deserialize_number_from_string_or_zero")]
    pub season_number: u32,
    #[serde(default, deserialize_with = "deserialize_number_from_string_or_zero")]
    pub vote_average: f64,
    #[serde(default, with = "arc_str_serde")]
    pub cover: Arc<str>,
    #[serde(default, with = "arc_str_serde")]
    pub cover_big: Arc<str>,
    #[serde(default, with = "arc_str_serde")]
    pub cover_tmdb: Arc<str>,
    #[serde(default, with = "arc_str_serde")]
    pub duration: Arc<str>,
}

crate::impl_coalesced_serde!(XtreamSeriesInfoSeason, AIR_DATE_ALIAS_GROUPS);

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(remote = "Self")]
#[allow(non_snake_case)]
pub struct XtreamSeriesInfoInfo {
    #[serde(default, with = "arc_str_unique_serde")]
    pub name: Arc<str>,
    #[serde(default, with = "arc_str_serde")]
    pub cover: Arc<str>,
    #[serde(default, with = "arc_str_serde")]
    pub plot: Arc<str>,
    #[serde(default, with = "arc_str_serde")]
    pub cast: Arc<str>,
    #[serde(default, with = "arc_str_serde")]
    pub director: Arc<str>,
    #[serde(default, with = "arc_str_serde")]
    pub genre: Arc<str>,
    #[serde(default, with = "arc_str_serde")]
    pub release_date: Arc<str>,
    #[serde(default, with = "arc_str_serde")]
    pub last_modified: Arc<str>,
    #[serde(default, deserialize_with = "deserialize_number_from_string_or_zero")]
    pub rating: f64,
    #[serde(default, deserialize_with = "deserialize_number_from_string_or_zero")]
    pub rating_5based: f64,
    #[serde(default, deserialize_with = "deserialize_as_string_array")]
    pub backdrop_path: Option<Vec<Arc<str>>>,
    #[serde(default, deserialize_with = "deserialize_number_from_string")]
    pub tmdb: Option<u32>,
    #[serde(default, with = "arc_str_serde")]
    pub youtube_trailer: Arc<str>,
    #[serde(default, with = "arc_str_serde")]
    pub episode_run_time: Arc<str>,
    #[serde(default, deserialize_with = "deserialize_number_from_string_or_zero")]
    pub category_id: u32,
}

crate::impl_coalesced_serde!(XtreamSeriesInfoInfo, SERIES_INFO_ALIAS_GROUPS);

#[allow(non_snake_case)]
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(remote = "Self")]
pub struct XtreamSeriesInfoEpisodeInfo {
    #[serde(default, with = "arc_str_serde")]
    pub air_date: Arc<str>,
    #[serde(default, with = "arc_str_serde")]
    pub crew: Arc<str>,
    #[serde(default, with = "arc_str_option_serde")]
    pub plot: Option<Arc<str>>,
    #[serde(default, deserialize_with = "deserialize_number_from_string_or_zero")]
    pub rating: f64,
    #[serde(default, deserialize_with = "deserialize_number_from_string")]
    pub id: Option<u32>,
    #[serde(default, deserialize_with = "deserialize_number_from_string_or_zero")]
    pub duration_secs: u32,
    #[serde(default, with = "arc_str_serde")]
    pub duration: Arc<str>,
    #[serde(default, with = "arc_str_serde")]
    pub movie_image: Arc<str>,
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
    #[serde(default, deserialize_with = "deserialize_number_from_string_or_zero")]
    pub bitrate: u32,
}

crate::impl_coalesced_serde!(XtreamSeriesInfoEpisodeInfo, EPISODE_INFO_ALIAS_GROUPS);

// Used for serde_json deserialization, cannot be used with bincode
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct XtreamSeriesInfoEpisode {
    #[serde(default, deserialize_with = "deserialize_number_from_string_or_zero")]
    pub id: u32,
    #[serde(default, deserialize_with = "deserialize_number_from_string_or_zero")]
    pub episode_num: u32,
    #[serde(default, with = "arc_str_unique_serde")]
    pub title: Arc<str>,
    #[serde(default, with = "arc_str_null_is_none_serde")]
    pub container_extension: Arc<str>,
    #[serde(default)]
    pub info: Option<XtreamSeriesInfoEpisodeInfo>,
    #[serde(default, with = "arc_str_option_null_if_empty_serde")]
    pub custom_sid: Option<Arc<str>>,
    #[serde(default, with = "arc_str_serde")]
    pub added: Arc<str>,
    #[serde(default, deserialize_with = "deserialize_number_from_string_or_zero")]
    pub season: u32,
    #[serde(default, with = "arc_str_unique_serde")]
    pub direct_source: Arc<str>,
}

impl XtreamSeriesInfoEpisode {
    pub fn get_id(&self) -> u32 { self.id }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct XtreamSeriesInfo {
    #[serde(default)]
    pub seasons: Option<Vec<XtreamSeriesInfoSeason>>,
    #[serde(default)]
    pub info: XtreamSeriesInfoInfo,
    #[serde(default, serialize_with = "serialize_episodes", deserialize_with = "deserialize_episodes")]
    pub episodes: Option<Vec<XtreamSeriesInfoEpisode>>,
}

// sometimes episodes are a map with season as key, sometimes an array
fn deserialize_episodes<'de, D>(deserializer: D) -> Result<Option<Vec<XtreamSeriesInfoEpisode>>, D::Error>
where
    D: Deserializer<'de>,
{
    // read as generic value
    let value = Value::deserialize(deserializer)?;
    match value {
        Value::Null => Ok(None),
        Value::Array(array) => {
            if array.is_empty() {
                Ok(None)
            } else {
                let mut result = Vec::new();
                for inner in array {
                    if let Some(inner_array) = inner.as_array() {
                        // Nested array case: [[ep1, ep2], [ep3]]
                        for item in inner_array {
                            let ep: XtreamSeriesInfoEpisode =
                                serde_json::from_value(item.clone()).map_err(serde::de::Error::custom)?;
                            result.push(ep);
                        }
                    } else if inner.is_object() {
                        // Flat array case: [ep1, ep2, ep3]
                        let ep: XtreamSeriesInfoEpisode =
                            serde_json::from_value(inner.clone()).map_err(serde::de::Error::custom)?;
                        result.push(ep);
                    }
                }
                Ok(if result.is_empty() { None } else { Some(result) })
            }
        }
        Value::Object(object) => {
            if object.is_empty() {
                Ok(None)
            } else {
                let mut result = Vec::new();
                for (_key, val) in object {
                    if let Some(inner_array) = val.as_array() {
                        for item in inner_array {
                            let ep: XtreamSeriesInfoEpisode =
                                serde_json::from_value(item.clone()).map_err(serde::de::Error::custom)?;
                            result.push(ep);
                        }
                    }
                }
                Ok(Some(result))
            }
        }
        _ => Err(serde::de::Error::custom("Invalid format for episodes")),
    }
}

fn serialize_episodes<S>(episodes: &Option<Vec<XtreamSeriesInfoEpisode>>, serializer: S) -> Result<S::Ok, S::Error>
where
    S: Serializer,
{
    match episodes {
        None => {
            let map = serializer.serialize_map(Some(0))?;
            map.end()
        }
        Some(list) => {
            if list.is_empty() {
                let map = serializer.serialize_map(Some(0))?;
                return map.end();
            }
            let mut seasons: BTreeMap<String, Vec<&XtreamSeriesInfoEpisode>> = BTreeMap::new();
            for ep in list {
                seasons.entry(ep.season.to_string()).or_default().push(ep);
            }

            seasons.serialize(serializer)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{XtreamLoginInfo, XtreamSeriesInfo, XtreamVideoInfo};
    use crate::model::{ProxyUserStatus, SeriesStreamProperties};
    use serde_json::json;

    #[test]
    fn episode_picture_is_read_under_both_names() {
        for (json, expected) in [
            (r#"{"cover_big":"http://a/big.jpg"}"#, "http://a/big.jpg"),
            (r#"{"movie_image":"","cover_big":"http://a/big.jpg"}"#, "http://a/big.jpg"),
            (r#"{"cover_big":"http://a/big.jpg","movie_image":"http://a/still.jpg"}"#, "http://a/still.jpg"),
        ] {
            let info: super::XtreamSeriesInfoEpisodeInfo = serde_json::from_str(json).expect("episode info");
            assert_eq!(info.movie_image.as_ref(), expected, "{json}");
        }
    }

    #[test]
    fn xtream_video_info_accepts_numeric_tmdb_id() {
        let parsed: XtreamVideoInfo = serde_json::from_value(json!({
            "info": {
                "tmdb_id": 1285728,
                "name": "A Normal Woman"
            },
            "movie_data": {
                "stream_id": 982447,
                "name": "A Normal Woman - 2025",
                "added": "1771006438",
                "category_id": "727",
                "container_extension": "mkv",
                "direct_source": ""
            }
        }))
        .expect("numeric tmdb_id should deserialize");

        assert_eq!(parsed.info.tmdb_id.as_ref(), "1285728");
    }

    #[test]
    fn xtream_video_info_accepts_tmdb_and_release_date_variants_with_canonical_precedence() {
        let variant: XtreamVideoInfo = serde_json::from_value(json!({
            "info": {
                "tmdb": 603,
                "releaseDate": "1999-03-31",
                "name": "The Matrix"
            },
            "movie_data": { "stream_id": 1 }
        }))
        .expect("variant vod info deserializes");
        assert_eq!(variant.info.tmdb_id.as_ref(), "603");
        assert_eq!(variant.info.releasedate.as_deref(), Some("1999-03-31"));

        let numeric_date: XtreamVideoInfo = serde_json::from_value(json!({
            "info": {
                "tmdb_id": "",
                "tmdb": "604",
                "releasedate": "   ",
                "release_date": 2003,
                "name": "Reloaded"
            },
            "movie_data": { "stream_id": 2 }
        }))
        .expect("fallback numeric vod info deserializes");
        assert_eq!(numeric_date.info.tmdb_id.as_ref(), "604");
        assert_eq!(numeric_date.info.releasedate.as_deref(), Some("2003"));

        let canonical_wins: XtreamVideoInfo = serde_json::from_value(json!({
            "info": {
                "tmdb": 999,
                "tmdb_id": "605",
                "release_date": "2000-01-01",
                "releasedate": "2003-11-05",
                "name": "Revolutions"
            },
            "movie_data": { "stream_id": 3 }
        }))
        .expect("coexisting vod info deserializes");
        assert_eq!(canonical_wins.info.tmdb_id.as_ref(), "605");
        assert_eq!(canonical_wins.info.releasedate.as_deref(), Some("2003-11-05"));

        let serialized = serde_json::to_value(&canonical_wins.info).expect("vod info serializes");
        assert_eq!(serialized.get("tmdb_id"), Some(&json!("605")));
        assert_eq!(serialized.get("releasedate"), Some(&json!("2003-11-05")));
        assert!(serialized.get("tmdb").is_none());
        assert!(serialized.get("release_date").is_none());
        assert!(serialized.get("releaseDate").is_none());
    }

    #[test]
    fn xtream_series_info_accepts_tmdb_id_and_release_date_variants_across_info_seasons_and_episodes() {
        let parsed: XtreamSeriesInfo = serde_json::from_value(json!({
            "seasons": [
                {
                    "season_number": 1,
                    "name": "Season 1",
                    "releaseDate": "2020-01-01"
                }
            ],
            "info": {
                "name": "Example Show",
                "tmdb_id": "1399",
                "release_date": "",
                "releaseDate": "2011-04-17"
            },
            "episodes": {
                "1": [
                    {
                        "id": 101,
                        "episode_num": 1,
                        "season": 1,
                        "title": "Winter Is Coming",
                        "container_extension": "mkv",
                        "info": {
                            "air_date": "   ",
                            "releasedate": "2011-04-17"
                        }
                    },
                    {
                        "id": 102,
                        "episode_num": 2,
                        "season": 1,
                        "title": "The Kingsroad",
                        "container_extension": "mkv",
                        "info": {
                            "releasedate": "2099-01-01",
                            "air_date": "2011-04-24"
                        }
                    }
                ]
            }
        }))
        .expect("series info with variants deserializes");

        assert_eq!(parsed.info.tmdb, Some(1399));
        assert_eq!(parsed.info.release_date.as_ref(), "2011-04-17");
        assert_eq!(parsed.seasons.as_ref().expect("seasons")[0].air_date.as_ref(), "2020-01-01");

        let props = SeriesStreamProperties::from_info_without_existing(&parsed, 77);
        assert_eq!(props.tmdb, Some(1399));
        assert_eq!(props.release_date.as_deref(), Some("2011-04-17"));

        let details = props.details.expect("series details");
        assert_eq!(details.year, Some(2011));
        assert_eq!(details.seasons.expect("seasons")[0].air_date.as_deref(), Some("2020-01-01"));
        let episodes = details.episodes.expect("episodes");
        assert_eq!(episodes[0].release_date.as_ref(), "2011-04-17");
        assert_eq!(episodes[1].release_date.as_ref(), "2011-04-24");

        let serialized_info = serde_json::to_value(&parsed.info).expect("series info serializes");
        assert_eq!(serialized_info.get("tmdb"), Some(&json!(1399)));
        assert_eq!(serialized_info.get("release_date"), Some(&json!("2011-04-17")));
        assert!(serialized_info.get("tmdb_id").is_none());
        assert!(serialized_info.get("releaseDate").is_none());
    }

    #[test]
    fn test_xtream_info_non_scalar_alias_values_fall_back_and_decode_empty() {
        let series_info: XtreamSeriesInfo = serde_json::from_value(json!({
            "seasons": [
                {"season_number": 1, "air_date": [], "release_date": "2011-04-17"},
                {"season_number": 2, "air_date": {}, "releaseDate": false}
            ],
            "info": {
                "name": "Example",
                "tmdb": [],
                "tmdb_id": "1399",
                "release_date": [],
                "releaseDate": "2011-04-17"
            },
            "episodes": {
                "1": [
                    {
                        "id": 1,
                        "episode_num": 1,
                        "title": "Ep1",
                        "container_extension": "mkv",
                        "info": {"air_date": {}, "releasedate": "2011-04-17"}
                    },
                    {
                        "id": 2,
                        "episode_num": 2,
                        "title": "Ep2",
                        "container_extension": "mkv",
                        "info": {"air_date": false}
                    }
                ]
            }
        }))
        .expect("series info with non-scalar alias values deserializes");

        assert_eq!(series_info.info.tmdb, Some(1399));
        assert_eq!(series_info.info.release_date.as_ref(), "2011-04-17");
        let seasons = series_info.seasons.expect("seasons present");
        assert_eq!(seasons[0].air_date.as_ref(), "2011-04-17");
        assert_eq!(seasons[1].air_date.as_ref(), "");
        let episodes = series_info.episodes.expect("episodes present");
        assert_eq!(episodes[0].info.as_ref().expect("ep1 info").air_date.as_ref(), "2011-04-17");
        assert_eq!(episodes[1].info.as_ref().expect("ep2 info").air_date.as_ref(), "");

        let series_only_empty: XtreamSeriesInfo = serde_json::from_value(json!({
            "info": {
                "name": "Empty",
                "tmdb": [],
                "release_date": false
            },
            "episodes": {}
        }))
        .expect("series info with non-scalar values alone deserializes");
        assert_eq!(series_only_empty.info.tmdb, None);
        assert_eq!(series_only_empty.info.release_date.as_ref(), "");

        let video_info: XtreamVideoInfo = serde_json::from_value(json!({
            "info": {
                "tmdb_id": [],
                "tmdb": 603,
                "releasedate": {},
                "releaseDate": "1999-03-31"
            },
            "movie_data": {"stream_id": 10}
        }))
        .expect("video info with non-scalar alias values deserializes");
        assert_eq!(video_info.info.tmdb_id.as_ref(), "603");
        assert_eq!(video_info.info.releasedate.as_deref(), Some("1999-03-31"));

        let video_only_empty: XtreamVideoInfo = serde_json::from_value(json!({
            "info": {
                "tmdb_id": {},
                "releasedate": false
            },
            "movie_data": {"stream_id": 11}
        }))
        .expect("video info with non-scalar values alone deserializes");
        assert_eq!(video_only_empty.info.tmdb_id.as_ref(), "");
        assert_eq!(video_only_empty.info.releasedate, None);
    }

    #[test]
    fn xtream_login_info_skips_none_limits_and_round_trips() {
        let minimal = XtreamLoginInfo {
            status: Some(ProxyUserStatus::Active),
            exp_date: Some(1_893_456_000),
            ..XtreamLoginInfo::default()
        };
        let encoded = serde_json::to_string(&minimal).expect("serializes");
        assert!(!encoded.contains("max_connections"), "{encoded}");
        assert!(!encoded.contains("active_connections"), "{encoded}");
        let decoded: XtreamLoginInfo = serde_json::from_str(&encoded).expect("deserializes");
        assert_eq!(decoded, minimal);

        let full = XtreamLoginInfo {
            status: Some(ProxyUserStatus::Active),
            exp_date: Some(1_893_456_000),
            max_connections: Some(2),
            active_connections: Some(1),
        };
        let full_encoded = serde_json::to_string(&full).expect("serializes full");
        let full_decoded: XtreamLoginInfo = serde_json::from_str(&full_encoded).expect("deserializes full");
        assert_eq!(full_decoded, full);
    }
}
