use shared::{
    concat_string,
    error::TuliproxError,
    model::{
        normalize_episode_title, EpisodeStreamProperties, InputType, LibraryContentType, PlaylistGroup, PlaylistItem,
        PlaylistItemHeader, PlaylistItemType, SeriesStreamDetailEpisodeProperties, SeriesStreamDetailProperties,
        SeriesStreamDetailSeasonProperties, SeriesStreamProperties, StreamProperties, UUIDType,
        VideoStreamDetailProperties, VideoStreamProperties, XtreamCluster,
    },
    utils::{concat_path_leading_slash, generate_local_playlist_uuid, parse_imdb_id, Internable},
};
use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::Arc,
};
use tuliprox_core::model::{AppConfig, ConfigInput, LibraryConfig};
use tuliprox_library::library::{
    resolve_metadata_storage_path, Actor, EpisodeMetadata, MediaMetadata, MetadataAsyncIter, MetadataCacheEntry,
    TechnicalMetadata, VideoClipMetadata,
};

fn thumbnail_url(entry: &MetadataCacheEntry, api_base_path: &str) -> Option<String> {
    entry
        .thumbnail_hash
        .as_ref()
        .map(|_| concat_path_leading_slash(api_base_path, &format!("library/thumbnail/{}", entry.uuid)))
}

fn episode_thumbnail_url(episode: &EpisodeMetadata, api_base_path: &str) -> Option<String> {
    episode
        .thumbnail_id
        .as_deref()
        .map(|id| concat_path_leading_slash(api_base_path, &format!("library/thumbnail/{id}")))
}

fn duration_secs_to_xtream_duration(duration_secs: u32) -> Arc<str> {
    let hours = duration_secs / 3600;
    let minutes = (duration_secs % 3600) / 60;
    let seconds = duration_secs % 60;
    format!("{hours:02}:{minutes:02}:{seconds:02}").into()
}

fn technical_duration_secs(technical: Option<&TechnicalMetadata>) -> Option<u32> {
    technical.and_then(|metadata| metadata.duration_secs).filter(|value| *value > 0)
}

fn technical_bitrate(technical: Option<&TechnicalMetadata>) -> u32 {
    technical.and_then(|metadata| metadata.bitrate).filter(|value| *value > 0).unwrap_or_default()
}

fn join_actor_names(actors: &[Actor]) -> Arc<str> {
    let mut names = String::new();
    for (idx, actor) in actors.iter().enumerate() {
        if idx > 0 {
            names.push_str(", ");
        }
        names.push_str(&actor.name);
    }
    names.intern()
}

fn youtube_trailer_key(videos: Option<&[VideoClipMetadata]>) -> Option<&str> {
    videos?.iter().find(|video| video.site.eq_ignore_ascii_case("youtube")).map(|video| video.key.as_str())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CatalogKind {
    Video,
    Music,
}

/// The `library` input: movie and series entries only, never music tracks.
pub async fn download_library_playlist(
    client: &reqwest::Client,
    app_config: &Arc<AppConfig>,
    input: &ConfigInput,
) -> (Vec<PlaylistGroup>, Vec<TuliproxError>) {
    download_catalog_playlist(client, app_config, input, CatalogKind::Video).await
}

/// The `music_library` input: music entries only, grouped by album artist.
pub async fn download_music_library_playlist(
    client: &reqwest::Client,
    app_config: &Arc<AppConfig>,
    input: &ConfigInput,
) -> (Vec<PlaylistGroup>, Vec<TuliproxError>) {
    download_catalog_playlist(client, app_config, input, CatalogKind::Music).await
}

#[allow(clippy::too_many_lines)]
async fn download_catalog_playlist(
    _client: &reqwest::Client,
    app_config: &Arc<AppConfig>,
    input: &ConfigInput,
    kind: CatalogKind,
) -> (Vec<PlaylistGroup>, Vec<TuliproxError>) {
    let config = &*app_config.config.load();
    let failure = |error: String| (vec![], vec![TuliproxError::RepositoryLibrary(error)]);
    let Some(library_config) = config.library.as_ref().filter(|library| library.enabled) else {
        return failure("Library is disabled or unavailable".into());
    };
    let api_base_path =
        concat_path_leading_slash(config.web_ui.as_ref().and_then(|w| w.path.as_deref()).unwrap_or(""), "api/v1");

    let storage_path =
        resolve_metadata_storage_path(config.metadata_update.as_ref(), &config.storage_dir).join("library");
    let mut metadata_iter = match MetadataAsyncIter::try_new(&storage_path).await {
        Ok(iter) => iter,
        Err(err) => return failure(format!("Failed to open Library catalog: {err}")),
    };
    let mut group_movies = PlaylistGroup {
        id: 0,
        title: library_config.playlist.movie_category.clone(),
        channels: vec![],
        xtream_cluster: XtreamCluster::Video,
    };
    let mut group_series = PlaylistGroup {
        id: 0,
        title: library_config.playlist.series_category.clone(),
        channels: vec![],
        xtream_cluster: XtreamCluster::Series,
    };
    let mut music_groups: Vec<PlaylistGroup> = vec![];
    let mut music_group_indexes: HashMap<Arc<str>, usize> = HashMap::new();
    let roots = directory_roots(library_config, input);
    // Series identity follows the input config alone: a selecting
    // input always derives its ids, an input without a selection
    // keeps the plain series uuid.
    let derived_identity = !input.directories.is_empty();
    loop {
        let mut entry = match metadata_iter.try_next().await {
            Ok(Some(entry)) => entry,
            Ok(None) => break,
            Err(err) => return failure(format!("Failed to read Library catalog: {err}")),
        };
        // An empty root list matches nothing: the input selects no enabled
        // directory, so it emits nothing instead of the whole catalog.
        if entry_emits(&mut entry, kind, &roots).is_none() {
            continue;
        }
        match kind {
            CatalogKind::Video => match entry.metadata {
                MediaMetadata::Movie(_) => {
                    to_playlist_item(
                        &entry,
                        &input.name,
                        &library_config.playlist.movie_category,
                        &api_base_path,
                        &mut group_movies.channels,
                        derived_identity,
                    );
                }
                MediaMetadata::Series(_) => {
                    to_playlist_item(
                        &entry,
                        &input.name,
                        &library_config.playlist.series_category,
                        &api_base_path,
                        &mut group_series.channels,
                        derived_identity,
                    );
                }
                // Music tracks stay out of the video library input.
                MediaMetadata::Music(_) => {}
            },
            CatalogKind::Music => {
                if let Some(item) = build_music_playlist_item(
                    &entry,
                    &input.name,
                    &library_config.playlist.music_category,
                    &api_base_path,
                ) {
                    let group_title = Arc::clone(&item.header.group);
                    let group_index = if let Some(index) = music_group_indexes.get(&group_title) {
                        *index
                    } else {
                        music_groups.push(PlaylistGroup {
                            id: 0,
                            title: Arc::clone(&group_title),
                            channels: vec![],
                            xtream_cluster: XtreamCluster::Video,
                        });
                        let index = music_groups.len() - 1;
                        music_group_indexes.insert(group_title, index);
                        index
                    };
                    if let Some(group) = music_groups.get_mut(group_index) {
                        group.channels.push(item);
                    }
                }
            }
        }
    }

    if kind == CatalogKind::Music {
        return (music_groups, vec![]);
    }
    let mut groups = vec![];
    if !group_movies.channels.is_empty() {
        groups.push(group_movies);
    }
    if !group_series.channels.is_empty() {
        groups.push(group_series);
    }

    (groups, vec![])
}

fn to_playlist_item(
    entry: &MetadataCacheEntry,
    input_name: &Arc<str>,
    group_name: &str,
    api_base_path: &str,
    channels: &mut Vec<PlaylistItem>,
    derived_identity: bool,
) {
    match &entry.metadata {
        MediaMetadata::Movie(_) => {
            channels.push(build_movie_playlist_item(entry, input_name, group_name, api_base_path));
        }
        MediaMetadata::Series(_) => {
            if let Some((series_info, episodes)) =
                build_series_playlist_items(entry, input_name, group_name, api_base_path, derived_identity)
            {
                channels.push(series_info);
                channels.extend(episodes);
            }
        }
        MediaMetadata::Music(_) => {}
    }
}

fn resolve_library_logo(entry: &MetadataCacheEntry, api_base_path: &str) -> Arc<str> {
    entry.metadata.poster().or(thumbnail_url(entry, api_base_path).as_deref()).map_or_else(|| "".intern(), Arc::from)
}

fn build_movie_playlist_item(
    entry: &MetadataCacheEntry,
    input_name: &Arc<str>,
    group_name: &str,
    api_base_path: &str,
) -> PlaylistItem {
    let metadata = &entry.metadata;
    let additional_properties = metadata_cache_entry_to_xtream_movie_info(entry, api_base_path);
    let title: Arc<str> = shared::utils::unique_arc_str(metadata.title());
    let group = group_name.intern();

    PlaylistItem {
        header: PlaylistItemHeader {
            uuid: UUIDType::from_valid_uuid(&entry.uuid),
            name: Arc::clone(&title),
            title,
            group,
            logo: resolve_library_logo(entry, api_base_path),
            url: concat_string!("file://", &entry.file_path).into(),
            xtream_cluster: XtreamCluster::Video,
            additional_properties,
            item_type: PlaylistItemType::LocalVideo,
            input_name: Arc::clone(input_name),
            ..PlaylistItemHeader::default()
        },
    }
}

/// Whether one catalog entry emits under the roots. A series row
/// spans roots, so the video input filters its episodes by the
/// roots and omits it only when none remain; movies and music keep
/// the row-level check on the file path. Series identity does not
/// ride on this filter; it follows the input selection alone.
fn entry_emits(entry: &mut MetadataCacheEntry, kind: CatalogKind, roots: &[DirectoryRoot]) -> Option<()> {
    if kind == CatalogKind::Video && matches!(entry.metadata, MediaMetadata::Series(_)) {
        return filter_series_to_roots(entry, roots);
    }
    roots.iter().any(|root| root_reaches_path(root, Path::new(&entry.file_path))).then_some(())
}

/// Keeps only the episodes under one of the roots and rebuilds the
/// counts from them. Returns None when no episode remains: the
/// series is omitted from the input.
fn filter_series_to_roots(entry: &mut MetadataCacheEntry, roots: &[DirectoryRoot]) -> Option<()> {
    let MediaMetadata::Series(series) = &mut entry.metadata else {
        return Some(());
    };
    let episodes = series.episodes.as_mut()?;
    episodes.retain(|episode| {
        !episode.file_path.is_empty() && roots.iter().any(|root| root_reaches_path(root, Path::new(&episode.file_path)))
    });
    if episodes.is_empty() {
        return None;
    }
    series.number_of_episodes = u32::try_from(episodes.len()).unwrap_or(u32::MAX);
    let kept: std::collections::HashSet<u32> = episodes.iter().map(|episode| episode.season).collect();
    if let Some(seasons) = series.seasons.as_mut() {
        seasons.retain(|season| kept.contains(&season.season_number));
        series.number_of_seasons = u32::try_from(seasons.len()).unwrap_or(u32::MAX);
    }
    Some(())
}

/// One scan directory an input reads, with the reach the scanner
/// uses: a recursive root covers every descendant, a non-recursive
/// root only the files directly inside it.
#[derive(Debug, Clone, PartialEq, Eq)]
struct DirectoryRoot {
    path: PathBuf,
    recursive: bool,
}

fn root_reaches_path(root: &DirectoryRoot, path: &Path) -> bool {
    if root.recursive {
        path.starts_with(&root.path)
    } else {
        path.parent() == Some(root.path.as_path())
    }
}

/// Roots an input reads: its `directories` selection, or every enabled
/// scan directory when the selection is empty. Matching follows the
/// scanner reach rule, so `/music` never matches `/music2` and a
/// non-recursive root never matches a subdirectory. No enabled
/// matching directory means no roots, and the caller emits nothing.
/// The root content type gates the input kind like the music index:
/// `music_library` reads Music and Auto roots only, the video input
/// never reads Music-only or Recording roots.
fn directory_roots(library_config: &LibraryConfig, input: &ConfigInput) -> Vec<DirectoryRoot> {
    let selected = &input.directories;
    let music_input = input.input_type == InputType::MusicLibrary;
    library_config
        .scan_directories
        .iter()
        .filter(|dir| {
            dir.enabled
                && (selected.is_empty() || selected.iter().any(|name| name.as_ref() == dir.name))
                && if music_input {
                    matches!(dir.content_type, LibraryContentType::Music | LibraryContentType::Auto)
                } else {
                    !matches!(dir.content_type, LibraryContentType::Music | LibraryContentType::Recording)
                }
        })
        .map(|dir| DirectoryRoot { path: PathBuf::from(&dir.path), recursive: dir.recursive })
        .collect()
}

/// Maps one music catalog entry to a local audio playlist item.
/// The album rides in the details description for display; the caption
/// keeps its global meaning (title, else name) like every item type.
fn build_music_playlist_item(
    entry: &MetadataCacheEntry,
    input_name: &Arc<str>,
    music_category: &str,
    api_base_path: &str,
) -> Option<PlaylistItem> {
    let music = match &entry.metadata {
        MediaMetadata::Music(music) => music,
        MediaMetadata::Movie(_) | MediaMetadata::Series(_) => return None,
    };
    let title: Arc<str> = shared::utils::unique_arc_str(music.title.as_str());
    let artist = music.artist.trim();
    let name: Arc<str> = if artist.is_empty() {
        Arc::clone(&title)
    } else {
        shared::utils::unique_arc_str(format!("{artist} - {}", music.title))
    };
    let group: Arc<str> = music
        .album_artist
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map_or_else(|| music_category.intern(), Internable::intern);
    let genre_text =
        if music.genres.is_empty() { music.genre.clone().unwrap_or_default() } else { music.genres.join(", ") };
    let album = music.album.trim();
    let logo: Arc<str> = thumbnail_url(entry, api_base_path).map_or_else(|| "".intern(), Arc::from);
    let year = music.year.and_then(shared::utils::validate_year);
    let duration_secs = music.duration_secs.filter(|value| *value > 0);
    let bitrate = music.bit_rate_kbps.filter(|value| *value > 0).unwrap_or_default().saturating_mul(1000);
    let container_extension =
        Path::new(&entry.file_path).extension().and_then(|s| s.to_str()).map(ToString::to_string).unwrap_or_default();
    let non_empty_arc = |value: &str| -> Option<Arc<str>> { (!value.is_empty()).then(|| value.intern()) };
    let url: Arc<str> = concat_string!("file://", &entry.file_path).into();

    let additional_properties = Some(StreamProperties::Video(Box::new(VideoStreamProperties {
        name: Arc::clone(&name),
        stream_icon: Arc::clone(&logo),
        added: entry.file_modified.intern(),
        container_extension: container_extension.intern(),
        year,
        stream_type: Some("movie".intern()),
        details: Some(VideoStreamDetailProperties {
            genre: non_empty_arc(&genre_text),
            description: non_empty_arc(album),
            plot: non_empty_arc(album),
            director: non_empty_arc(artist),
            actors: non_empty_arc(artist),
            cast: non_empty_arc(artist),
            release_date: year.map(|value| format!("{value}-01-01").intern()),
            cover_big: non_empty_arc(&logo),
            movie_image: non_empty_arc(&logo),
            duration_secs: duration_secs.map(|value| value.to_string().intern()),
            duration: duration_secs.map(duration_secs_to_xtream_duration),
            runtime: duration_secs.map(|value| value.to_string().intern()),
            bitrate,
            audio: non_empty_arc(music.content_type.trim()),
            ..VideoStreamDetailProperties::default()
        }),
        ..VideoStreamProperties::default()
    })));

    Some(PlaylistItem {
        header: PlaylistItemHeader {
            uuid: UUIDType::from_valid_uuid(&entry.uuid),
            name,
            title,
            group,
            logo,
            // The input url stays fixed through target mapping and plugin
            // stages, which may rewrite `url`; the target music catalog
            // derives track ids from it. No mapping field writes it.
            input_url: Arc::clone(&url),
            url,
            xtream_cluster: XtreamCluster::Video,
            additional_properties,
            item_type: PlaylistItemType::LocalAudio,
            input_name: Arc::clone(input_name),
            ..PlaylistItemHeader::default()
        },
    })
}

/// Identity of the series one input emits. An input with a
/// directory selection gets a stable identity derived from the
/// series uuid and the input name for every series, so two inputs
/// on different roots of one series persist as two series instead
/// of competing for one uuid, and the id never flips when an
/// episode file joins or leaves an unselected root. An input
/// without a selection keeps the plain series uuid. The string
/// form rides in the info item id and the episode parent code,
/// which is how the Xtream lookup and the virtual id mapping link
/// episodes to their info item.
fn series_item_identity(
    entry: &MetadataCacheEntry,
    input_name: &Arc<str>,
    derived_identity: bool,
) -> (UUIDType, Arc<str>) {
    if derived_identity {
        let derived = generate_local_playlist_uuid(
            &format!("{}:{input_name}", entry.uuid),
            PlaylistItemType::LocalSeriesInfo,
            &entry.uuid,
        );
        (derived, derived.to_string().into())
    } else {
        (UUIDType::from_valid_uuid(&entry.uuid), entry.uuid.clone().into())
    }
}

fn build_series_playlist_items(
    entry: &MetadataCacheEntry,
    input_name: &Arc<str>,
    group_name: &str,
    api_base_path: &str,
    derived_identity: bool,
) -> Option<(PlaylistItem, Vec<PlaylistItem>)> {
    let additional_properties = metadata_cache_entry_to_xtream_series_info(entry, api_base_path)?;
    let series_info = build_series_info_playlist_item(
        entry,
        input_name,
        group_name,
        api_base_path,
        &additional_properties,
        derived_identity,
    );
    let episodes = build_series_episode_playlist_items(
        entry,
        input_name,
        group_name,
        api_base_path,
        &additional_properties,
        derived_identity,
    );
    Some((series_info, episodes))
}

fn build_series_info_playlist_item(
    entry: &MetadataCacheEntry,
    input_name: &Arc<str>,
    group_name: &str,
    api_base_path: &str,
    additional_properties: &StreamProperties,
    derived_identity: bool,
) -> PlaylistItem {
    let metadata = &entry.metadata;
    let (uuid, id) = series_item_identity(entry, input_name, derived_identity);

    PlaylistItem {
        header: PlaylistItemHeader {
            uuid,
            id,
            name: shared::utils::unique_arc_str(metadata.title()),
            group: group_name.intern(),
            title: shared::utils::unique_arc_str(metadata.title()),
            logo: resolve_library_logo(entry, api_base_path),
            url: concat_string!("file://", &entry.file_path).into(),
            xtream_cluster: XtreamCluster::Series,
            item_type: PlaylistItemType::LocalSeriesInfo,
            input_name: Arc::clone(input_name),
            additional_properties: Some(additional_properties.clone()),
            ..PlaylistItemHeader::default()
        },
    }
}

fn build_series_episode_playlist_items(
    entry: &MetadataCacheEntry,
    input_name: &Arc<str>,
    group_name: &str,
    api_base_path: &str,
    additional_properties: &StreamProperties,
    derived_identity: bool,
) -> Vec<PlaylistItem> {
    let group_arc: Arc<str> = group_name.intern();
    let (_, series_id) = series_item_identity(entry, input_name, derived_identity);

    match additional_properties {
        StreamProperties::Series(series_properties) => series_properties
            .details
            .as_ref()
            .and_then(|details| details.episodes.as_ref())
            .map(|episodes| {
                episodes
                    .iter()
                    .map(|episode| {
                        build_series_episode_playlist_item(
                            entry,
                            input_name,
                            &group_arc,
                            api_base_path,
                            &series_id,
                            episode,
                        )
                    })
                    .collect()
            })
            .unwrap_or_default(),
        _ => vec![],
    }
}

fn build_series_episode_playlist_item(
    entry: &MetadataCacheEntry,
    input_name: &Arc<str>,
    group_name: &Arc<str>,
    api_base_path: &str,
    series_id: &Arc<str>,
    episode: &SeriesStreamDetailEpisodeProperties,
) -> PlaylistItem {
    let logo: Arc<str> = if episode.movie_image.is_empty() {
        resolve_library_logo(entry, api_base_path)
    } else {
        episode.movie_image.clone()
    };
    let container_extension = Path::new(&*episode.direct_source)
        .extension()
        .and_then(|s| s.to_str())
        .map(ToString::to_string)
        .unwrap_or_default();

    PlaylistItem {
        header: PlaylistItemHeader {
            id: episode.id.to_string().into(),
            parent_code: Arc::clone(series_id),
            uuid: generate_local_playlist_uuid(input_name, PlaylistItemType::LocalSeries, &episode.direct_source),
            logo: logo.clone(),
            name: episode.title.clone(),
            group: Arc::clone(group_name),
            title: episode.title.clone(),
            url: episode.direct_source.clone(),
            xtream_cluster: XtreamCluster::Series,
            item_type: PlaylistItemType::LocalSeries,
            category_id: 0,
            input_name: Arc::clone(input_name),
            additional_properties: Some(StreamProperties::Episode(Box::new(EpisodeStreamProperties {
                episode_id: episode.id,
                episode: episode.episode_num,
                season: episode.season,
                added: Some(episode.added.clone()),
                release_date: Some(episode.release_date.clone()),
                series_release_date: None,
                plot: episode.plot.clone(),
                tmdb: episode.tmdb,
                movie_image: logo,
                container_extension: container_extension.intern(),
                audio: None,
                video: None,
            }))),
            ..Default::default()
        },
    }
}

pub fn metadata_cache_entry_to_xtream_movie_info(
    entry: &MetadataCacheEntry,
    api_base_path: &str,
) -> Option<StreamProperties> {
    let movie = match &entry.metadata {
        MediaMetadata::Movie(m) => m,
        MediaMetadata::Series(_) | MediaMetadata::Music(_) => return None,
    };

    let binding = thumbnail_url(entry, api_base_path);
    let thumbnail_poster = binding.as_deref();
    let poster = movie.poster.as_deref().or(movie.fanart.as_deref()).or(thumbnail_poster);

    let container_extension =
        Path::new(&entry.file_path).extension().and_then(|s| s.to_str()).map(ToString::to_string).unwrap_or_default();

    let actor_names = movie.actors.as_deref().map(join_actor_names);
    let technical = movie.technical.as_ref();
    let duration_secs = technical_duration_secs(technical).or_else(|| movie.runtime.map(|runtime| runtime * 60));
    let duration = duration_secs.map(duration_secs_to_xtream_duration);
    let youtube_trailer = youtube_trailer_key(movie.videos.as_deref());

    let properties = VideoStreamProperties {
        name: movie.title.clone().into(),
        plugin_fingerprint: None,
        imdb: movie.imdb_id.as_deref().and_then(parse_imdb_id),
        imdb_rating: None,
        imdb_votes: None,
        effective_rating: None,
        year: movie.year.and_then(shared::utils::validate_year),
        tmdb_rating: None,
        category_id: 0,
        stream_id: 0,
        stream_icon: poster.unwrap_or("").to_owned().into(),
        direct_source: "".into(),
        custom_sid: None,
        added: entry.file_modified.intern(),
        container_extension: container_extension.intern(),
        rating: movie.rating,
        rating_5based: None,
        stream_type: Some("movie".intern()),
        trailer: youtube_trailer.map(Into::into),
        tmdb: movie.tmdb_id,
        is_adult: 0,
        details: Some(VideoStreamDetailProperties {
            kinopoisk_url: movie
                .tmdb_id
                .map(|id| concat_string!("https://www.themoviedb.org/movie/", &id.to_string()).into()),
            o_name: movie.original_title.clone().map(Into::into),
            cover_big: poster.map(Into::into),
            movie_image: poster.map(Into::into),
            release_date: movie.year.map(|y| format!("{y}-01-01").into()),
            episode_run_time: movie.runtime,
            director: movie.directors.as_ref().map(|d| d.join(", ").into()),
            youtube_trailer: youtube_trailer.map(Into::into),
            actors: actor_names.clone(),
            cast: actor_names.clone(),
            genre: movie.genres.as_ref().map(|g| g.join(", ").into()),
            description: movie.plot.clone().map(Into::into),
            plot: movie.plot.clone().map(Into::into),
            age: None,
            mpaa_rating: movie.mpaa.clone().map(Into::into),
            rating_count_kinopoisk: 0,
            country: None,
            backdrop_path: movie
                .fanart
                .as_ref()
                .filter(|s| !s.is_empty())
                .map(|f| vec![f.clone().into()])
                .or_else(|| poster.map(|p| vec![p.into()])),
            duration_secs: duration_secs.map(|value| value.to_string().into()),
            duration: duration.clone(),
            video: technical.and_then(|metadata| metadata.video.as_ref()).map(|value| value.as_str().into()),
            audio: technical.and_then(|metadata| metadata.audio.as_ref()).map(|value| value.as_str().into()),
            bitrate: technical_bitrate(technical),
            runtime: duration_secs.map(|value| value.to_string().into()),
            status: Some("Released".intern()),
        }),
    };

    Some(StreamProperties::Video(Box::new(properties)))
}

#[allow(clippy::too_many_lines)]
pub fn metadata_cache_entry_to_xtream_series_info(
    entry: &MetadataCacheEntry,
    api_base_path: &str,
) -> Option<StreamProperties> {
    let series = match &entry.metadata {
        MediaMetadata::Movie(_) | MediaMetadata::Music(_) => return None,
        MediaMetadata::Series(m) => m,
    };

    let actor_names: Arc<str> = series.actors.as_deref().map(join_actor_names).unwrap_or_default();
    let release_date = series.year.map(|y| format!("{y}-01-01"));
    let youtube_trailer = youtube_trailer_key(series.videos.as_deref()).unwrap_or_default();
    let series_thumbnail = thumbnail_url(entry, api_base_path);
    let series_art = series.poster.clone().or(series_thumbnail.clone());

    let mut season_data = HashMap::new();
    series.seasons.as_ref().iter().for_each(|seasons| {
        seasons.iter().for_each(|season_metadata| {
            let season_art = season_metadata.poster_path.clone().or_else(|| series_art.clone());
            season_data.insert(
                season_metadata.season_number,
                SeriesStreamDetailSeasonProperties {
                    name: season_metadata.name.clone().into(),
                    season_number: season_metadata.season_number,
                    episode_count: 0,
                    overview: season_metadata.overview.clone().map(Into::into),
                    air_date: season_metadata.air_date.clone().map(Into::into),
                    cover: season_art.clone().map(Into::into),
                    cover_tmdb: season_art.clone().map(Into::into),
                    cover_big: season_art.map(Into::into),
                    duration: Some(String::from("0").into()),
                },
            );
        });
    });

    let episodes = series.episodes.as_ref().map(|episodes| {
        episodes
            .iter()
            .filter(|episode| !episode.file_path.is_empty())
            .map(|episode| {
                let container_extension = Path::new(&episode.file_path)
                    .extension()
                    .and_then(|s| s.to_str())
                    .map(ToString::to_string)
                    .unwrap_or_default();
                let episode_release_date = episode.aired.as_ref().map(ToString::to_string).unwrap_or_default();
                let tmdb_id = (episode.tmdb_id > 0).then_some(episode.tmdb_id);
                let raw_episode_title: Arc<str> = episode.title.clone().into();
                let series_title: Arc<str> = series.title.clone().into();
                let technical = episode.technical.as_ref();
                let duration_secs =
                    technical_duration_secs(technical).or_else(|| episode.runtime.map(|runtime| runtime * 60));

                let season_entry =
                    season_data.entry(episode.season).or_insert_with(|| SeriesStreamDetailSeasonProperties {
                        name: concat_string!(&series.title, " ", &episode.season.to_string()).into(),
                        season_number: episode.season,
                        episode_count: 0,
                        overview: None,
                        air_date: episode.aired.clone().map(Into::into),
                        cover: series_art.clone().map(Into::into),
                        cover_tmdb: series_art.clone().map(Into::into),
                        cover_big: series_art.clone().map(Into::into),
                        duration: None,
                    });
                season_entry.episode_count = season_entry.episode_count.saturating_add(1);

                SeriesStreamDetailEpisodeProperties {
                    id: tmdb_id.unwrap_or_default(),
                    episode_num: episode.episode,
                    season: episode.season,
                    title: normalize_episode_title(&raw_episode_title, &series_title, episode.season, episode.episode),
                    container_extension: container_extension.into(),
                    custom_sid: None,
                    added: episode.file_modified.to_string().into(),
                    direct_source: episode.file_path.clone().into(),
                    tmdb: tmdb_id,
                    release_date: episode_release_date.clone().into(),
                    series_release_date: None,
                    plot: episode.plot.clone().map(Into::into),
                    crew: Some(Arc::clone(&actor_names)),
                    duration_secs: duration_secs.unwrap_or_default(),
                    duration: duration_secs.map(duration_secs_to_xtream_duration).unwrap_or_default(),
                    movie_image: episode
                        .thumb
                        .clone()
                        .or_else(|| episode_thumbnail_url(episode, api_base_path))
                        .or_else(|| series_art.clone())
                        .unwrap_or_default()
                        .into(),
                    audio: technical.and_then(|metadata| metadata.audio.as_ref()).map(|value| value.as_str().into()),
                    video: technical.and_then(|metadata| metadata.video.as_ref()).map(|value| value.as_str().into()),
                    bitrate: technical_bitrate(technical),
                    rating: None,
                }
            })
            .collect::<Vec<_>>()
    });

    let mut seasons = season_data.into_values().collect::<Vec<_>>();
    seasons.sort_by_key(|s| s.season_number);

    let properties = SeriesStreamProperties {
        name: series.title.clone().into(),
        plugin_fingerprint: None,
        imdb: series.imdb_id.as_deref().and_then(parse_imdb_id),
        imdb_rating: None,
        imdb_votes: None,
        effective_rating: None,
        tmdb_rating: None,
        category_id: 0,
        series_id: 0,
        backdrop_path: series
            .fanart
            .as_ref()
            .filter(|s| !s.is_empty())
            .map(|f| vec![f.clone().into()])
            .or_else(|| series_art.as_ref().filter(|s| !s.is_empty()).map(|p| vec![p.clone().into()])),
        cast: Arc::clone(&actor_names),
        cover: series_art.unwrap_or_default().into(),
        director: series.directors.as_ref().map(|d| d.join(", ")).unwrap_or_default().into(),
        episode_run_time: None,
        genre: series.genres.as_ref().map(|d| d.join(", ").into()),
        last_modified: Some(series.last_updated.to_string().into()),
        plot: series.plot.clone().map(Into::into),
        rating: series.rating.unwrap_or(0f64),
        rating_5based: 0.0,
        release_date: release_date.map(Into::into),
        youtube_trailer: youtube_trailer.into(),
        tmdb: series.tmdb_id,
        details: Some(SeriesStreamDetailProperties::new(series.year, seasons, episodes)),
    };

    Some(StreamProperties::Series(Box::new(properties)))
}

#[cfg(test)]
mod tests {
    use super::{
        build_music_playlist_item, download_library_playlist, download_music_library_playlist,
        metadata_cache_entry_to_xtream_series_info, thumbnail_url, to_playlist_item,
    };
    use arc_swap::{ArcSwap, ArcSwapOption};
    use shared::{
        foundation::{get_field_value, get_filter, ValueProvider},
        model::{
            ConfigPaths, InputType, ItemField, LibraryConfigDto, LibraryPlaylistConfigDto, PlaylistGroup, PlaylistItem,
            PlaylistItemType, StreamProperties, UUIDType, XtreamCluster,
        },
    };
    use std::{path::Path, sync::Arc};
    use tuliprox_core::{
        model::{
            ApiProxyConfig, AppConfig, Config, ConfigInput, CustomStreamResponse, HdHomeRunConfig, LibraryConfig,
            MediaToolCapabilities, SourcesConfig,
        },
        utils::FileLockManager,
    };
    use tuliprox_library::library::{
        resolve_metadata_storage_path, EpisodeMetadata, MediaMetadata, MetadataCacheEntry, MovieMetadata,
        MusicMetadata, SeriesMetadata, TechnicalMetadata,
    };

    #[test]
    fn thumbnail_url_uses_v1_api_prefix() {
        let mut entry = MetadataCacheEntry::new(
            "/tmp/video.mkv".to_string(),
            123,
            456,
            MediaMetadata::Movie(MovieMetadata::default()),
        );
        entry.uuid = "test-uuid-123".to_string();
        entry.thumbnail_hash = Some("thumb-hash".to_string());

        assert_eq!(thumbnail_url(&entry, "/api/v1").as_deref(), Some("/api/v1/library/thumbnail/test-uuid-123"),);
    }

    #[test]
    fn music_entries_do_not_become_playlist_items() {
        let entry = MetadataCacheEntry::new(
            "/music/Artist/Album/01 - Song.mp3".to_string(),
            123,
            456,
            MediaMetadata::Music(MusicMetadata {
                title: "Song".to_string(),
                artist: "Artist".to_string(),
                album: "Album".to_string(),
                size_bytes: 123,
                suffix: "mp3".to_string(),
                content_type: "audio/mpeg".to_string(),
                ..MusicMetadata::default()
            }),
        );
        let mut channels = Vec::new();
        to_playlist_item(&entry, &Arc::from("library"), "Local Movies", "/api/v1", &mut channels, false);
        assert_eq!(channels.len(), 0);
        assert!(super::metadata_cache_entry_to_xtream_movie_info(&entry, "/api/v1").is_none());
        assert!(metadata_cache_entry_to_xtream_series_info(&entry, "/api/v1").is_none());
    }

    #[test]
    fn library_metadata_imdb_ids_become_stream_property_ids() {
        let movie = MetadataCacheEntry::new(
            "/tmp/movie/matrix.mkv".to_string(),
            123,
            456,
            MediaMetadata::Movie(MovieMetadata {
                title: "The Matrix".to_string(),
                imdb_id: Some("tt0133093".to_string()),
                ..MovieMetadata::default()
            }),
        );
        let Some(StreamProperties::Video(video)) = super::metadata_cache_entry_to_xtream_movie_info(&movie, "/api/v1")
        else {
            panic!("expected movie stream properties");
        };
        assert_eq!(video.imdb, Some(133_093));

        let series = MetadataCacheEntry::new(
            "/tmp/show/S01E01.mkv".to_string(),
            123,
            456,
            MediaMetadata::Series(SeriesMetadata {
                title: "Breaking Bad".to_string(),
                imdb_id: Some("tt0903747".to_string()),
                ..SeriesMetadata::default()
            }),
        );
        let Some(StreamProperties::Series(series_props)) =
            metadata_cache_entry_to_xtream_series_info(&series, "/api/v1")
        else {
            panic!("expected series stream properties");
        };
        assert_eq!(series_props.imdb, Some(903_747));
    }

    #[test]
    fn library_metadata_without_an_imdb_id_stays_unset() {
        let entry = MetadataCacheEntry::new(
            "/tmp/movie/matrix.mkv".to_string(),
            123,
            456,
            MediaMetadata::Movie(MovieMetadata {
                title: "The Matrix".to_string(),
                imdb_id: Some("not-an-id".to_string()),
                ..MovieMetadata::default()
            }),
        );
        let Some(StreamProperties::Video(video)) = super::metadata_cache_entry_to_xtream_movie_info(&entry, "/api/v1")
        else {
            panic!("expected movie stream properties");
        };
        assert_eq!(video.imdb, None);
    }

    #[test]
    fn series_episode_uses_local_thumbnail_when_episode_thumb_missing() {
        let entry = MetadataCacheEntry::new(
            "/tmp/show/S01E01.mkv".to_string(),
            123,
            456,
            MediaMetadata::Series(SeriesMetadata {
                title: "Test Series".to_string(),
                episodes: Some(vec![EpisodeMetadata {
                    title: "Episode 1".to_string(),
                    season: 1,
                    episode: 1,
                    file_path: "/tmp/show/S01E01.mkv".to_string(),
                    thumbnail_id: Some("31fedbc18dca3fa273fba98afda584486ad4f1d8e1ca06740435b97b14f2ec8b".to_string()),
                    ..EpisodeMetadata::default()
                }]),
                ..SeriesMetadata::default()
            }),
        );

        let Some(StreamProperties::Series(series)) = metadata_cache_entry_to_xtream_series_info(&entry, "/api/v1")
        else {
            panic!("expected series stream properties");
        };
        let episodes = series.details.as_ref().and_then(|details| details.episodes.as_ref()).expect("episodes missing");
        let episode = episodes.first().expect("episode missing");

        assert_eq!(
            episode.movie_image.as_ref(),
            "/api/v1/library/thumbnail/31fedbc18dca3fa273fba98afda584486ad4f1d8e1ca06740435b97b14f2ec8b",
        );
    }

    #[test]
    fn series_info_uses_local_thumbnail_when_series_poster_missing() {
        let mut entry = MetadataCacheEntry::new(
            "/tmp/show/S01E01.mkv".to_string(),
            123,
            456,
            MediaMetadata::Series(SeriesMetadata {
                title: "Test Series".to_string(),
                episodes: Some(vec![EpisodeMetadata {
                    title: "Episode 1".to_string(),
                    season: 1,
                    episode: 1,
                    file_path: "/tmp/show/S01E01.mkv".to_string(),
                    ..EpisodeMetadata::default()
                }]),
                ..SeriesMetadata::default()
            }),
        );
        entry.uuid = "series-thumb-uuid".to_string();
        entry.thumbnail_hash = Some("thumb-hash".to_string());

        let Some(StreamProperties::Series(series)) = metadata_cache_entry_to_xtream_series_info(&entry, "/api/v1")
        else {
            panic!("expected series stream properties");
        };

        assert_eq!(series.cover.as_ref(), "/api/v1/library/thumbnail/series-thumb-uuid");

        let seasons = series.details.as_ref().and_then(|details| details.seasons.as_ref()).expect("seasons missing");
        let season = seasons.first().expect("season missing");
        assert_eq!(season.cover.as_deref(), Some("/api/v1/library/thumbnail/series-thumb-uuid"));
        assert_eq!(season.cover_tmdb.as_deref(), Some("/api/v1/library/thumbnail/series-thumb-uuid"));
        assert_eq!(season.cover_big.as_deref(), Some("/api/v1/library/thumbnail/series-thumb-uuid"));
        assert!(season.overview.is_none());
    }

    #[test]
    fn series_episode_falls_back_to_series_thumbnail_when_episode_thumb_missing() {
        let mut entry = MetadataCacheEntry::new(
            "/tmp/show/S01E01.mkv".to_string(),
            123,
            456,
            MediaMetadata::Series(SeriesMetadata {
                title: "Test Series".to_string(),
                episodes: Some(vec![EpisodeMetadata {
                    title: "Episode 1".to_string(),
                    season: 1,
                    episode: 1,
                    file_path: "/tmp/show/S01E01.mkv".to_string(),
                    ..EpisodeMetadata::default()
                }]),
                ..SeriesMetadata::default()
            }),
        );
        entry.uuid = "series-thumb-uuid".to_string();
        entry.thumbnail_hash = Some("thumb-hash".to_string());

        let Some(StreamProperties::Series(series)) = metadata_cache_entry_to_xtream_series_info(&entry, "/api/v1")
        else {
            panic!("expected series stream properties");
        };
        let episodes = series.details.as_ref().and_then(|details| details.episodes.as_ref()).expect("episodes missing");
        let episode = episodes.first().expect("episode missing");

        assert_eq!(episode.movie_image.as_ref(), "/api/v1/library/thumbnail/series-thumb-uuid");
    }

    #[test]
    fn movie_info_prefers_local_technical_metadata_for_probe_fields() {
        let entry = MetadataCacheEntry::new(
            "/tmp/movie/Test.Movie.2024.mkv".to_string(),
            123,
            456,
            MediaMetadata::Movie(MovieMetadata {
                title: "Test Movie".to_string(),
                runtime: Some(90),
                technical: Some(TechnicalMetadata {
                    video: Some("{\"codec_name\":\"hevc\"}".to_string()),
                    audio: Some("{\"codec_name\":\"aac\"}".to_string()),
                    duration_secs: Some(5_430),
                    bitrate: Some(8_200_000),
                }),
                ..MovieMetadata::default()
            }),
        );

        let Some(StreamProperties::Video(video)) = super::metadata_cache_entry_to_xtream_movie_info(&entry, "/api/v1")
        else {
            panic!("expected video stream properties");
        };
        let details = video.details.as_ref().expect("details missing");

        assert_eq!(details.video.as_deref(), Some("{\"codec_name\":\"hevc\"}"));
        assert_eq!(details.audio.as_deref(), Some("{\"codec_name\":\"aac\"}"));
        assert_eq!(details.duration_secs.as_deref(), Some("5430"));
        assert_eq!(details.duration.as_deref(), Some("01:30:30"));
        assert_eq!(details.runtime.as_deref(), Some("5430"));
        assert_eq!(details.bitrate, 8_200_000);
    }

    #[test]
    fn series_episode_prefers_local_technical_metadata_for_probe_fields() {
        let entry = MetadataCacheEntry::new(
            "/tmp/show/S01E01.mkv".to_string(),
            123,
            456,
            MediaMetadata::Series(SeriesMetadata {
                title: "Test Series".to_string(),
                episodes: Some(vec![EpisodeMetadata {
                    title: "Episode 1".to_string(),
                    season: 1,
                    episode: 1,
                    file_path: "/tmp/show/S01E01.mkv".to_string(),
                    technical: Some(TechnicalMetadata {
                        video: Some("{\"codec_name\":\"h264\"}".to_string()),
                        audio: Some("{\"codec_name\":\"ac3\"}".to_string()),
                        duration_secs: Some(1_541),
                        bitrate: Some(3_100_000),
                    }),
                    ..EpisodeMetadata::default()
                }]),
                ..SeriesMetadata::default()
            }),
        );

        let Some(StreamProperties::Series(series)) = metadata_cache_entry_to_xtream_series_info(&entry, "/api/v1")
        else {
            panic!("expected series stream properties");
        };
        let episodes = series.details.as_ref().and_then(|details| details.episodes.as_ref()).expect("episodes missing");
        let episode = episodes.first().expect("episode missing");

        assert_eq!(episode.video.as_deref(), Some("{\"codec_name\":\"h264\"}"));
        assert_eq!(episode.audio.as_deref(), Some("{\"codec_name\":\"ac3\"}"));
        assert_eq!(episode.duration_secs, 1_541);
        assert_eq!(episode.duration.as_ref(), "00:25:41");
        assert_eq!(episode.bitrate, 3_100_000);
    }

    #[test]
    fn library_movie_maps_year_to_video_stream_properties() {
        let entry = MetadataCacheEntry::new(
            "/tmp/movie/matrix.mkv".to_string(),
            123,
            456,
            MediaMetadata::Movie(MovieMetadata {
                title: "The Matrix".to_string(),
                year: Some(1999),
                ..MovieMetadata::default()
            }),
        );
        let Some(StreamProperties::Video(video)) = super::metadata_cache_entry_to_xtream_movie_info(&entry, "/api/v1")
        else {
            panic!("expected movie stream properties");
        };
        assert_eq!(video.year, Some(1999));
        assert_eq!(video.effective_year(), Some(1999));
    }

    fn music_entry(path: &str, uuid: &str, music: MusicMetadata) -> MetadataCacheEntry {
        let mut entry = MetadataCacheEntry::new(path.to_string(), 123, 456, MediaMetadata::Music(music));
        entry.uuid = uuid.to_string();
        entry.thumbnail_hash = Some("thumb-hash".to_string());
        entry
    }

    fn jazz_entry() -> MetadataCacheEntry {
        music_entry(
            "/music/kids/jazz/01 - So What.mp3",
            "22222222-2222-4222-a222-222222222222",
            MusicMetadata {
                title: "So What".to_string(),
                artist: "Miles Davis".to_string(),
                album_artist: Some("Miles Davis".to_string()),
                album: "Kind of Blue".to_string(),
                year: Some(1959),
                genre: Some("Jazz".to_string()),
                genres: vec!["Jazz".to_string()],
                duration_secs: Some(545),
                bit_rate_kbps: Some(320),
                size_bytes: 123,
                suffix: "mp3".to_string(),
                content_type: "audio/mpeg".to_string(),
                ..MusicMetadata::default()
            },
        )
    }

    #[test]
    fn music_item_maps_every_field_from_the_catalog_entry() {
        let entry = jazz_entry();
        let item = build_music_playlist_item(&entry, &Arc::from("music"), "Music", "/api/v1").expect("music item");

        assert_eq!(item.header.title.as_ref(), "So What");
        assert_eq!(item.header.name.as_ref(), "Miles Davis - So What");
        assert_eq!(item.header.group.as_ref(), "Miles Davis");
        assert_eq!(item.header.url.as_ref(), "file:///music/kids/jazz/01 - So What.mp3");
        // The frozen input url carries the same file path for the target
        // music catalog, even when mapping later rewrites `url`.
        assert_eq!(item.header.input_url.as_ref(), "file:///music/kids/jazz/01 - So What.mp3");
        assert_eq!(item.header.logo.as_ref(), "/api/v1/library/thumbnail/22222222-2222-4222-a222-222222222222");
        assert_eq!(item.header.input_name.as_ref(), "music");
        assert_eq!(item.header.item_type, PlaylistItemType::LocalAudio);
        assert!(item.header.item_type.is_local());
        assert!(item.header.item_type.is_video());
        assert_eq!(item.header.item_type.cluster(), XtreamCluster::Video);
        assert_eq!(item.header.xtream_cluster, XtreamCluster::Video);
        assert_eq!(item.header.uuid.to_valid_uuid(), "22222222-2222-4222-A222-222222222222");

        let Some(StreamProperties::Video(video)) = &item.header.additional_properties else {
            panic!("expected video stream properties");
        };
        assert_eq!(video.year, Some(1959));
        assert_eq!(video.effective_year(), Some(1959));
        assert_eq!(video.container_extension.as_ref(), "mp3");
        assert_eq!(video.stream_icon.as_ref(), "/api/v1/library/thumbnail/22222222-2222-4222-a222-222222222222");
        let details = video.details.as_ref().expect("details missing");
        assert_eq!(details.genre.as_deref(), Some("Jazz"));
        assert_eq!(details.description.as_deref(), Some("Kind of Blue"));
        assert_eq!(details.director.as_deref(), Some("Miles Davis"));
        assert_eq!(details.release_date.as_deref(), Some("1959-01-01"));
        assert_eq!(details.duration.as_deref(), Some("00:09:05"));
        assert_eq!(details.duration_secs.as_deref(), Some("545"));
        assert_eq!(details.bitrate, 320_000);
    }

    #[test]
    fn music_item_without_artist_falls_back_to_title_and_music_category() {
        let mut entry = music_entry(
            "/music/loose/Song.flac",
            "33333333-3333-3333-3333-333333333333",
            MusicMetadata {
                title: "Song".to_string(),
                genres: vec!["Jazz".to_string(), "Blues".to_string()],
                size_bytes: 123,
                suffix: "flac".to_string(),
                ..MusicMetadata::default()
            },
        );
        entry.thumbnail_hash = None;
        let item = build_music_playlist_item(&entry, &Arc::from("music"), "Music", "/api/v1").expect("music item");

        assert_eq!(item.header.title.as_ref(), "Song");
        assert_eq!(item.header.name.as_ref(), "Song");
        assert_eq!(item.header.group.as_ref(), "Music");
        assert_eq!(item.header.logo.as_ref(), "");
        assert_eq!(get_field_value(&item, ItemField::Caption).as_ref(), "Song");
        let Some(StreamProperties::Video(video)) = &item.header.additional_properties else {
            panic!("expected video stream properties");
        };
        let details = video.details.as_ref().expect("details missing");
        assert_eq!(details.genre.as_deref(), Some("Jazz, Blues"));
        assert!(details.description.is_none());
    }

    #[test]
    fn music_item_filter_fields_see_the_mapped_values() {
        let entry = jazz_entry();
        let item = build_music_playlist_item(&entry, &Arc::from("music"), "Music", "/api/v1").expect("music item");

        assert_eq!(get_field_value(&item, ItemField::Title).as_ref(), "So What");
        assert_eq!(get_field_value(&item, ItemField::Name).as_ref(), "Miles Davis - So What");
        assert_eq!(get_field_value(&item, ItemField::Group).as_ref(), "Miles Davis");
        assert_eq!(get_field_value(&item, ItemField::Genre).as_ref(), "Jazz");
        assert_eq!(get_field_value(&item, ItemField::Year).as_ref(), "1959");
        assert_eq!(get_field_value(&item, ItemField::Url).as_ref(), "file:///music/kids/jazz/01 - So What.mp3");
        assert_eq!(get_field_value(&item, ItemField::Input).as_ref(), "music");
        // Caption keeps its global meaning for LocalAudio too: the title.
        // The album stays in the details description and in the file path.
        assert_eq!(get_field_value(&item, ItemField::Caption).as_ref(), "So What");

        let provider = ValueProvider { pli: &item, match_as_ascii: false };
        let matches = |text: &str| get_filter(text, None).expect("filter parses").filter(&provider);
        assert!(matches(r#"Genre ~ "Jazz""#));
        assert!(!matches(r#"Genre ~ "Rock""#));
        assert!(matches(r#"Url ~ "/music/kids/.*""#));
        assert!(matches(r#"Title ~ "So What""#));
        assert!(matches(r#"Name ~ "Miles Davis""#));
        assert!(matches(r#"Group ~ "Miles Davis""#));
        assert!(matches("Year = 1959"));
        assert!(matches(r#"Input ~ "music""#));
        assert!(!matches(r#"Caption ~ "Kind of Blue""#));
        assert!(!matches(r#"Caption = "Kind of Blue""#));
        assert!(matches(r#"Caption ~ "So What""#));
        assert!(matches(r#"Caption = "So What""#));
        assert!(matches(r#"Url ~ ".*/jazz/.*""#));
        assert!(matches("type = vod"));
    }

    #[test]
    fn music_builder_ignores_video_entries() {
        let entry = MetadataCacheEntry::new(
            "/tmp/movie.mkv".to_string(),
            123,
            456,
            MediaMetadata::Movie(MovieMetadata { title: "Movie".to_string(), ..MovieMetadata::default() }),
        );
        assert!(build_music_playlist_item(&entry, &Arc::from("music"), "Music", "/api/v1").is_none());
    }

    fn catalog_app_config(storage_dir: &Path, library: Option<LibraryConfig>) -> Arc<AppConfig> {
        Arc::new(AppConfig {
            config: Arc::new(ArcSwap::from_pointee(Config {
                storage_dir: storage_dir.to_string_lossy().into_owned(),
                library,
                ..Config::default()
            })),
            sources: Arc::new(ArcSwap::from_pointee(SourcesConfig::default())),
            hdhomerun: Arc::new(ArcSwapOption::<HdHomeRunConfig>::default()),
            plugins: Arc::default(),
            api_proxy: Arc::new(ArcSwapOption::<ApiProxyConfig>::default()),
            file_locks: Arc::new(FileLockManager::default()),
            paths: Arc::new(ArcSwap::from_pointee(ConfigPaths {
                home_path: String::new(),
                config_path: String::new(),
                storage_path: String::new(),
                config_file_path: String::new(),
                sources_file_path: String::new(),
                mapping_file_path: None,
                mapping_files_used: None,
                template_file_path: None,
                template_files_used: None,
                failover_file_path: None,
                api_proxy_file_path: String::new(),
                custom_stream_response_path: None,
            })),
            custom_stream_response: Arc::new(ArcSwapOption::<CustomStreamResponse>::default()),
            access_token_secret: [0; 32],
            encrypt_secret: [0; 16],
            media_tools: Arc::new(MediaToolCapabilities::new()),
            failover: Arc::default(),
        })
    }

    fn enabled_library_config() -> LibraryConfig {
        let mut config = LibraryConfig::from(&LibraryConfigDto {
            enabled: true,
            playlist: LibraryPlaylistConfigDto {
                movie_category: "Local Movies".to_string(),
                series_category: "Local TV Shows".to_string(),
                music_category: "Music".to_string(),
            },
            ..LibraryConfigDto::default()
        });
        config.scan_directories = vec![
            tuliprox_core::model::LibraryScanDirectory {
                enabled: true,
                path: "/movies".to_string(),
                name: "movies".to_string(),
                recursive: true,
                ..Default::default()
            },
            tuliprox_core::model::LibraryScanDirectory {
                enabled: true,
                path: "/music".to_string(),
                name: "music".to_string(),
                recursive: true,
                ..Default::default()
            },
        ];
        config
    }

    #[tokio::test]
    async fn music_library_download_reads_only_music_entries_grouped_by_album_artist() {
        let temp = tempfile::tempdir().expect("tempdir");
        let storage_dir = temp.path().to_string_lossy().into_owned();
        let catalog_dir = resolve_metadata_storage_path(None, &storage_dir).join("library");
        std::fs::create_dir_all(&catalog_dir).expect("catalog dir");

        let movie = MetadataCacheEntry::new(
            "/movies/Film.mkv".to_string(),
            123,
            456,
            MediaMetadata::Movie(MovieMetadata { title: "Film".to_string(), ..MovieMetadata::default() }),
        );
        let mut second_track = jazz_entry();
        second_track.file_path = "/music/kids/jazz/02 - Freddie Freeloader.mp3".to_string();
        if let MediaMetadata::Music(music) = &mut second_track.metadata {
            music.title = "Freddie Freeloader".to_string();
        }
        let loose_track = music_entry(
            "/music/loose/Loose.flac",
            "44444444-4444-4444-4444-444444444444",
            MusicMetadata {
                title: "Loose".to_string(),
                album: "Singles".to_string(),
                size_bytes: 123,
                suffix: "flac".to_string(),
                ..MusicMetadata::default()
            },
        );
        for (index, entry) in [movie, jazz_entry(), second_track, loose_track].iter().enumerate() {
            let content = serde_json::to_string(entry).expect("entry serializes");
            std::fs::write(catalog_dir.join(format!("entry-{index}.json")), content).expect("entry writes");
        }

        let app_config = catalog_app_config(temp.path(), Some(enabled_library_config()));
        let client = reqwest::Client::new();
        let music_input =
            ConfigInput { name: Arc::from("music"), input_type: InputType::MusicLibrary, ..ConfigInput::default() };
        let (groups, errors) = download_music_library_playlist(&client, &app_config, &music_input).await;
        assert!(errors.is_empty());
        let mut grouped: Vec<(&str, Vec<&str>)> = groups
            .iter()
            .map(|group| {
                let mut names: Vec<&str> = group.channels.iter().map(|item| item.header.name.as_ref()).collect();
                names.sort_unstable();
                (group.title.as_ref(), names)
            })
            .collect();
        grouped.sort_by_key(|(title, _)| *title);
        assert_eq!(
            grouped,
            [
                ("Miles Davis", vec!["Miles Davis - Freddie Freeloader", "Miles Davis - So What"]),
                ("Music", vec!["Loose"])
            ]
        );
        assert!(groups
            .iter()
            .flat_map(|group| &group.channels)
            .all(|item| item.header.item_type == PlaylistItemType::LocalAudio));
        assert!(groups.iter().all(|group| group.channels.iter().all(|item| item.header.group == group.title)));

        let video_input =
            ConfigInput { name: Arc::from("video"), input_type: InputType::Library, ..ConfigInput::default() };
        let (groups, errors) = download_library_playlist(&client, &app_config, &video_input).await;
        assert!(errors.is_empty());
        assert_eq!(groups.len(), 1);
        assert_eq!(groups[0].title.as_ref(), "Local Movies");
        assert_eq!(groups[0].channels.len(), 1);
        assert_eq!(groups[0].channels[0].header.item_type, PlaylistItemType::LocalVideo);
    }

    #[tokio::test]
    async fn input_directories_limit_emitted_entries_component_wise() {
        let temp = tempfile::tempdir().expect("tempdir");
        let storage_dir = temp.path().to_string_lossy().into_owned();
        let catalog_dir = resolve_metadata_storage_path(None, &storage_dir).join("library");
        std::fs::create_dir_all(&catalog_dir).expect("catalog dir");

        let movie = MetadataCacheEntry::new(
            "/movies/Film.mkv".to_string(),
            123,
            456,
            MediaMetadata::Movie(MovieMetadata { title: "Film".to_string(), ..MovieMetadata::default() }),
        );
        let in_music = music_entry(
            "/music/track-one.mp3",
            "55555555-5555-4555-a555-555555555555",
            MusicMetadata {
                title: "One".to_string(),
                size_bytes: 123,
                suffix: "mp3".to_string(),
                ..Default::default()
            },
        );
        let in_music2 = music_entry(
            "/music2/track-two.mp3",
            "66666666-6666-4666-a666-666666666666",
            MusicMetadata {
                title: "Two".to_string(),
                size_bytes: 123,
                suffix: "mp3".to_string(),
                ..Default::default()
            },
        );
        for (index, entry) in [movie, in_music, in_music2].iter().enumerate() {
            let content = serde_json::to_string(entry).expect("entry serializes");
            std::fs::write(catalog_dir.join(format!("entry-{index}.json")), content).expect("entry writes");
        }

        let mut library = enabled_library_config();
        library.scan_directories = [("/music", "music"), ("/music2", "music2"), ("/movies", "movies")]
            .iter()
            .map(|(path, name)| tuliprox_core::model::LibraryScanDirectory {
                enabled: true,
                path: (*path).to_string(),
                name: (*name).to_string(),
                ..Default::default()
            })
            .collect();
        let app_config = catalog_app_config(temp.path(), Some(library));
        let client = reqwest::Client::new();
        let names = |groups: &[PlaylistGroup]| -> Vec<String> {
            let mut titles: Vec<String> =
                groups.iter().flat_map(|g| g.channels.iter().map(|i| i.header.title.to_string())).collect();
            titles.sort();
            titles
        };

        // `/music` must not match `/music2/track-two.mp3`.
        let music_input = ConfigInput {
            name: Arc::from("music"),
            input_type: InputType::MusicLibrary,
            directories: vec![Arc::from("music")],
            ..ConfigInput::default()
        };
        let (groups, errors) = download_music_library_playlist(&client, &app_config, &music_input).await;
        assert!(errors.is_empty());
        assert_eq!(names(&groups), vec!["One"]);

        // No selection emits every directory (music kind only).
        let music_all = ConfigInput { directories: vec![], ..music_input.clone() };
        let (groups, errors) = download_music_library_playlist(&client, &app_config, &music_all).await;
        assert!(errors.is_empty());
        assert_eq!(names(&groups), vec!["One", "Two"]);

        let video_input = ConfigInput {
            name: Arc::from("video"),
            input_type: InputType::Library,
            directories: vec![Arc::from("movies")],
            ..ConfigInput::default()
        };
        let (groups, errors) = download_library_playlist(&client, &app_config, &video_input).await;
        assert!(errors.is_empty());
        assert_eq!(names(&groups), vec!["Film"]);

        let video_nowhere = ConfigInput { directories: vec![Arc::from("music")], ..video_input };
        let (groups, errors) = download_library_playlist(&client, &app_config, &video_nowhere).await;
        assert!(errors.is_empty());
        assert!(groups.is_empty());
    }

    #[tokio::test]
    async fn input_without_an_enabled_matching_directory_emits_nothing() {
        let temp = tempfile::tempdir().expect("tempdir");
        let storage_dir = temp.path().to_string_lossy().into_owned();
        let catalog_dir = resolve_metadata_storage_path(None, &storage_dir).join("library");
        std::fs::create_dir_all(&catalog_dir).expect("catalog dir");
        let entry = music_entry(
            "/music/track-one.mp3",
            "77777777-7777-4777-a777-777777777777",
            MusicMetadata {
                title: "One".to_string(),
                size_bytes: 123,
                suffix: "mp3".to_string(),
                ..Default::default()
            },
        );
        std::fs::write(catalog_dir.join("entry-0.json"), serde_json::to_string(&entry).expect("entry serializes"))
            .expect("entry writes");

        let mut library = enabled_library_config();
        library.scan_directories = vec![tuliprox_core::model::LibraryScanDirectory {
            enabled: false,
            path: "/music".to_string(),
            name: "music".to_string(),
            ..Default::default()
        }];
        let app_config = catalog_app_config(temp.path(), Some(library));
        let client = reqwest::Client::new();

        // The selection points at a disabled directory: no matching root,
        // so the input emits nothing instead of the whole catalog.
        let selected = ConfigInput {
            name: Arc::from("music"),
            input_type: InputType::MusicLibrary,
            directories: vec![Arc::from("music")],
            ..ConfigInput::default()
        };
        let (groups, errors) = download_music_library_playlist(&client, &app_config, &selected).await;
        assert!(errors.is_empty());
        assert!(groups.is_empty());

        // No selection and every directory disabled: still nothing.
        let unselected = ConfigInput { directories: vec![], ..selected };
        let (groups, errors) = download_music_library_playlist(&client, &app_config, &unselected).await;
        assert!(errors.is_empty());
        assert!(groups.is_empty());
    }

    fn series_channels(groups: &[PlaylistGroup]) -> Vec<&PlaylistItem> {
        groups.iter().flat_map(|group| &group.channels).collect()
    }

    #[tokio::test]
    #[allow(clippy::too_many_lines)]
    async fn series_identity_follows_the_input_directory_selection() {
        let temp = tempfile::tempdir().expect("tempdir");
        let storage_dir = temp.path().to_string_lossy().into_owned();
        let catalog_dir = resolve_metadata_storage_path(None, &storage_dir).join("library");
        std::fs::create_dir_all(&catalog_dir).expect("catalog dir");

        let series_uuid = "11111111-1111-4111-8111-111111111111";
        let episode = |season: u32, number: u32, path: &str| EpisodeMetadata {
            title: format!("Episode {number}"),
            season,
            episode: number,
            file_path: path.to_string(),
            ..EpisodeMetadata::default()
        };
        let mut series_entry = MetadataCacheEntry::new(
            "/movies-a/Show.S01E01.mkv".to_string(),
            123,
            456,
            MediaMetadata::Series(SeriesMetadata {
                title: "Show".to_string(),
                episodes: Some(vec![
                    episode(1, 1, "/movies-a/Show.S01E01.mkv"),
                    episode(1, 2, "/movies-b/Show.S01E02.mkv"),
                ]),
                ..SeriesMetadata::default()
            }),
        );
        series_entry.uuid = series_uuid.to_string();
        std::fs::write(
            catalog_dir.join("entry-0.json"),
            serde_json::to_string(&series_entry).expect("entry serializes"),
        )
        .expect("entry writes");

        let mut library = enabled_library_config();
        library.scan_directories = [("/movies-a", "a"), ("/movies-b", "b")]
            .iter()
            .map(|(path, name)| tuliprox_core::model::LibraryScanDirectory {
                enabled: true,
                path: (*path).to_string(),
                name: (*name).to_string(),
                ..Default::default()
            })
            .collect();
        let app_config = catalog_app_config(temp.path(), Some(library));
        let client = reqwest::Client::new();
        let input = |name: &str, directories: &[&str]| ConfigInput {
            name: Arc::from(name),
            input_type: InputType::Library,
            directories: directories.iter().map(|dir| Arc::from(*dir)).collect(),
            ..ConfigInput::default()
        };
        let (groups_a, errors) = download_library_playlist(&client, &app_config, &input("input-a", &["a"])).await;
        assert!(errors.is_empty(), "{errors:?}");
        let channels_a = series_channels(&groups_a);
        let info_a = channels_a
            .iter()
            .find(|item| item.header.item_type == PlaylistItemType::LocalSeriesInfo)
            .expect("partial A series info");
        let episode_a = channels_a
            .iter()
            .find(|item| item.header.item_type == PlaylistItemType::LocalSeries)
            .expect("partial A episode");
        assert_ne!(info_a.header.id.as_ref(), series_uuid, "a partial series does not keep the full series id");
        assert_ne!(info_a.header.uuid, UUIDType::from_valid_uuid(series_uuid));
        assert_eq!(episode_a.header.parent_code, info_a.header.id, "the episode points at the partial series");
        assert_eq!(episode_a.header.url.as_ref(), "/movies-a/Show.S01E01.mkv");

        // The same partial input derives the same identity again, and
        // the other root derives a different one.
        let (groups_a2, _) = download_library_playlist(&client, &app_config, &input("input-a", &["a"])).await;
        let info_a2 = series_channels(&groups_a2)
            .into_iter()
            .find(|item| item.header.item_type == PlaylistItemType::LocalSeriesInfo)
            .expect("partial A series info again");
        assert_eq!(info_a2.header.id, info_a.header.id);
        assert_eq!(info_a2.header.uuid, info_a.header.uuid);

        let (groups_b, errors) = download_library_playlist(&client, &app_config, &input("input-b", &["b"])).await;
        assert!(errors.is_empty(), "{errors:?}");
        let channels_b = series_channels(&groups_b);
        let info_b = channels_b
            .iter()
            .find(|item| item.header.item_type == PlaylistItemType::LocalSeriesInfo)
            .expect("partial B series info");
        let episode_b = channels_b
            .iter()
            .find(|item| item.header.item_type == PlaylistItemType::LocalSeries)
            .expect("partial B episode");
        assert_ne!(info_b.header.id, info_a.header.id, "the two partial series stay distinct");
        assert_ne!(info_b.header.uuid, info_a.header.uuid);
        assert_eq!(episode_b.header.parent_code, info_b.header.id);
        assert_eq!(episode_b.header.url.as_ref(), "/movies-b/Show.S01E02.mkv");
        assert_ne!(episode_a.header.uuid, episode_b.header.uuid);

        // Without a directory selection the full series keeps its uuid.
        let (groups_all, errors) = download_library_playlist(&client, &app_config, &input("input-all", &[])).await;
        assert!(errors.is_empty(), "{errors:?}");
        let channels_all = series_channels(&groups_all);
        let info_all = channels_all
            .iter()
            .find(|item| item.header.item_type == PlaylistItemType::LocalSeriesInfo)
            .expect("full series info");
        assert_eq!(info_all.header.id.as_ref(), series_uuid);
        assert_eq!(info_all.header.uuid, UUIDType::from_valid_uuid(series_uuid));
        let episodes_all: Vec<_> =
            channels_all.iter().filter(|item| item.header.item_type == PlaylistItemType::LocalSeries).collect();
        assert_eq!(episodes_all.len(), 2);
        assert!(episodes_all.iter().all(|item| item.header.parent_code.as_ref() == series_uuid));

        // An input with a directory selection always derives its
        // identity, even when the selection covers every episode:
        // the id must not flip when an episode file joins or leaves
        // an unselected root.
        let (groups_selected, errors) =
            download_library_playlist(&client, &app_config, &input("input-c", &["a", "b"])).await;
        assert!(errors.is_empty(), "{errors:?}");
        let channels_selected = series_channels(&groups_selected);
        let info_selected = channels_selected
            .iter()
            .find(|item| item.header.item_type == PlaylistItemType::LocalSeriesInfo)
            .expect("selected full series info");
        assert_ne!(info_selected.header.id.as_ref(), series_uuid, "a selected input never keeps the plain uuid");
        assert_ne!(info_selected.header.uuid, UUIDType::from_valid_uuid(series_uuid));
        assert_ne!(info_selected.header.id, info_a.header.id, "each selecting input derives its own identity");
        assert_ne!(info_selected.header.id, info_b.header.id);
        let episodes_selected: Vec<_> =
            channels_selected.iter().filter(|item| item.header.item_type == PlaylistItemType::LocalSeries).collect();
        assert_eq!(episodes_selected.len(), 2);
        assert!(episodes_selected.iter().all(|item| item.header.parent_code == info_selected.header.id));
    }

    #[tokio::test]
    async fn music_library_download_fails_when_library_is_disabled() {
        let temp = tempfile::tempdir().expect("tempdir");
        let app_config = catalog_app_config(temp.path(), None);
        let client = reqwest::Client::new();
        let input =
            ConfigInput { name: Arc::from("music"), input_type: InputType::MusicLibrary, ..ConfigInput::default() };

        let (groups, errors) = download_music_library_playlist(&client, &app_config, &input).await;

        assert!(groups.is_empty());
        assert_eq!(errors.len(), 1);
        assert!(errors[0].to_string().contains("Library is disabled"), "{}", errors[0]);
    }

    fn episode(path: &str, season: u32, episode_num: u32, title: &str) -> EpisodeMetadata {
        EpisodeMetadata {
            title: title.to_string(),
            season,
            episode: episode_num,
            file_path: path.to_string(),
            ..EpisodeMetadata::default()
        }
    }

    fn series_entry(
        representative: &str,
        uuid: &str,
        title: &str,
        seasons: &[u32],
        episodes: Vec<EpisodeMetadata>,
    ) -> MetadataCacheEntry {
        let mut entry = MetadataCacheEntry::new(
            representative.to_string(),
            123,
            456,
            MediaMetadata::Series(SeriesMetadata {
                title: title.to_string(),
                seasons: Some(
                    seasons
                        .iter()
                        .map(|number| tuliprox_library::library::SeasonMetadata {
                            id: 0,
                            air_date: None,
                            episode_count: 0,
                            name: String::new(),
                            overview: None,
                            poster_path: None,
                            season_number: *number,
                            vote_average: 0.0,
                            episodes: None,
                            networks: None,
                            credits: None,
                        })
                        .collect(),
                ),
                episodes: Some(episodes),
                ..SeriesMetadata::default()
            }),
        );
        entry.uuid = uuid.to_string();
        entry
    }

    fn two_root_library() -> LibraryConfig {
        let mut library = enabled_library_config();
        library.scan_directories = [("/alpha", "alpha"), ("/beta", "beta")]
            .iter()
            .map(|(path, name)| tuliprox_core::model::LibraryScanDirectory {
                enabled: true,
                path: (*path).to_string(),
                name: (*name).to_string(),
                recursive: true,
                ..Default::default()
            })
            .collect();
        library
    }

    fn write_catalog(temp: &tempfile::TempDir, entries: &[MetadataCacheEntry]) {
        let catalog_dir = resolve_metadata_storage_path(None, &temp.path().to_string_lossy()).join("library");
        std::fs::create_dir_all(&catalog_dir).expect("catalog dir");
        for (index, entry) in entries.iter().enumerate() {
            let content = serde_json::to_string(entry).expect("entry serializes");
            std::fs::write(catalog_dir.join(format!("entry-{index}.json")), content).expect("entry writes");
        }
    }

    #[tokio::test]
    async fn series_input_filters_episodes_by_root_not_by_representative_path() {
        let temp = tempfile::tempdir().expect("tempdir");
        // The representative episode sits in /beta, the rest in /alpha.
        let show = series_entry(
            "/beta/Show/S01E01.mkv",
            "series-uuid-1",
            "Show",
            &[1, 2],
            vec![
                episode("/beta/Show/S01E01.mkv", 1, 1, "Beta Episode"),
                episode("/alpha/Show/S01E02.mkv", 1, 2, "Alpha Episode"),
                episode("/alpha/Show/S02E01.mkv", 2, 1, "Alpha Return"),
            ],
        );
        // Every episode outside the selected root: the series is omitted.
        let other = series_entry(
            "/beta/Other/S01E01.mkv",
            "series-uuid-2",
            "Other",
            &[1],
            vec![episode("/beta/Other/S01E01.mkv", 1, 1, "Other Episode")],
        );
        write_catalog(&temp, &[show, other]);
        let app_config = catalog_app_config(temp.path(), Some(two_root_library()));
        let client = reqwest::Client::new();
        let input = ConfigInput {
            name: Arc::from("video"),
            input_type: InputType::Library,
            directories: vec![Arc::from("alpha")],
            ..ConfigInput::default()
        };

        let (groups, errors) = download_library_playlist(&client, &app_config, &input).await;
        assert!(errors.is_empty());
        assert_eq!(groups.len(), 1);
        assert_eq!(groups[0].title.as_ref(), "Local TV Shows");
        let channels = &groups[0].channels;
        assert_eq!(
            channels.len(),
            3,
            "series info plus the two alpha episodes: {:?}",
            channels.iter().map(|c| c.header.title.to_string()).collect::<Vec<_>>()
        );
        assert_eq!(channels[0].header.item_type, PlaylistItemType::LocalSeriesInfo);
        assert_eq!(channels[0].header.title.as_ref(), "Show");
        let urls: Vec<&str> = channels[1..].iter().map(|item| item.header.url.as_ref()).collect();
        assert_eq!(urls, ["/alpha/Show/S01E02.mkv", "/alpha/Show/S02E01.mkv"]);
        let Some(StreamProperties::Series(info)) = &channels[0].header.additional_properties else {
            panic!("expected series properties");
        };
        let details = info.details.as_ref().expect("series details");
        let kept = details.episodes.as_ref().expect("kept episodes");
        assert_eq!(kept.len(), 2);
        let seasons = details.seasons.as_ref().expect("kept seasons");
        let counts: Vec<(u32, u32)> = seasons.iter().map(|s| (s.season_number, s.episode_count)).collect();
        assert_eq!(counts, [(1, 1), (2, 1)]);
    }

    #[tokio::test]
    async fn series_input_without_selection_keeps_every_episode() {
        let temp = tempfile::tempdir().expect("tempdir");
        let show = series_entry(
            "/beta/Show/S01E01.mkv",
            "series-uuid-1",
            "Show",
            &[1, 2],
            vec![
                episode("/beta/Show/S01E01.mkv", 1, 1, "Beta Episode"),
                episode("/alpha/Show/S01E02.mkv", 1, 2, "Alpha Episode"),
                episode("/alpha/Show/S02E01.mkv", 2, 1, "Alpha Return"),
            ],
        );
        write_catalog(&temp, &[show]);
        let app_config = catalog_app_config(temp.path(), Some(two_root_library()));
        let client = reqwest::Client::new();
        let input = ConfigInput { name: Arc::from("video"), input_type: InputType::Library, ..ConfigInput::default() };

        let (groups, errors) = download_library_playlist(&client, &app_config, &input).await;
        assert!(errors.is_empty());
        assert_eq!(groups.len(), 1);
        assert_eq!(groups[0].channels.len(), 4, "series info plus all three episodes");
        let beta_input = ConfigInput { directories: vec![Arc::from("beta")], ..input };
        let (groups, errors) = download_library_playlist(&client, &app_config, &beta_input).await;
        assert!(errors.is_empty());
        assert_eq!(groups.len(), 1);
        assert_eq!(groups[0].channels.len(), 2, "series info plus the beta episode only");
        assert_eq!(groups[0].channels[1].header.url.as_ref(), "/beta/Show/S01E01.mkv");
    }

    #[tokio::test]
    async fn input_roots_honor_the_directory_content_type() {
        use shared::model::LibraryContentType;

        let temp = tempfile::tempdir().expect("tempdir");
        let typed_library = |content_type: LibraryContentType| tuliprox_core::model::LibraryScanDirectory {
            enabled: true,
            content_type,
            ..Default::default()
        };
        let mut library = enabled_library_config();
        library.scan_directories = vec![
            tuliprox_core::model::LibraryScanDirectory {
                path: "/movies".to_string(),
                name: "movies".to_string(),
                ..typed_library(LibraryContentType::Movie)
            },
            tuliprox_core::model::LibraryScanDirectory {
                path: "/musicdir".to_string(),
                name: "musicdir".to_string(),
                ..typed_library(LibraryContentType::Music)
            },
            tuliprox_core::model::LibraryScanDirectory {
                path: "/auto".to_string(),
                name: "auto".to_string(),
                ..typed_library(LibraryContentType::Auto)
            },
        ];
        let track = |path: &str, uuid: &str, title: &str| {
            music_entry(
                path,
                uuid,
                MusicMetadata {
                    title: title.to_string(),
                    size_bytes: 123,
                    suffix: "mp3".to_string(),
                    ..Default::default()
                },
            )
        };
        let film = |path: &str, title: &str| {
            MetadataCacheEntry::new(
                path.to_string(),
                123,
                456,
                MediaMetadata::Movie(MovieMetadata { title: title.to_string(), ..MovieMetadata::default() }),
            )
        };
        write_catalog(
            &temp,
            &[
                track("/movies/Song In Movies.mp3", "track-uuid-1", "Song In Movies"),
                track("/musicdir/Song In Music.mp3", "track-uuid-2", "Song In Music"),
                track("/auto/Song In Auto.mp3", "track-uuid-3", "Song In Auto"),
                film("/musicdir/Film In Music.mkv", "Film In Music"),
                film("/movies/Film In Movies.mkv", "Film In Movies"),
                film("/auto/Film In Auto.mkv", "Film In Auto"),
            ],
        );
        let app_config = catalog_app_config(temp.path(), Some(library));
        let client = reqwest::Client::new();
        let titles = |groups: &[PlaylistGroup]| -> Vec<String> {
            let mut names: Vec<String> =
                groups.iter().flat_map(|g| g.channels.iter().map(|i| i.header.title.to_string())).collect();
            names.sort();
            names
        };

        let music_input =
            ConfigInput { name: Arc::from("music"), input_type: InputType::MusicLibrary, ..ConfigInput::default() };
        let (groups, errors) = download_music_library_playlist(&client, &app_config, &music_input).await;
        assert!(errors.is_empty());
        assert_eq!(titles(&groups), ["Song In Auto", "Song In Music"]);

        let video_input =
            ConfigInput { name: Arc::from("video"), input_type: InputType::Library, ..ConfigInput::default() };
        let (groups, errors) = download_library_playlist(&client, &app_config, &video_input).await;
        assert!(errors.is_empty());
        assert_eq!(titles(&groups), ["Film In Auto", "Film In Movies"]);
    }

    #[tokio::test]
    async fn non_recursive_input_root_does_not_emit_subdirectory_entries() {
        use shared::model::LibraryContentType;

        let temp = tempfile::tempdir().expect("tempdir");
        let mut library = enabled_library_config();
        library.scan_directories = vec![
            tuliprox_core::model::LibraryScanDirectory {
                enabled: true,
                path: "/media".to_string(),
                name: "top".to_string(),
                content_type: LibraryContentType::Auto,
                recursive: false,
                ..Default::default()
            },
            tuliprox_core::model::LibraryScanDirectory {
                enabled: true,
                path: "/media/private".to_string(),
                name: "private".to_string(),
                content_type: LibraryContentType::Auto,
                recursive: true,
                ..Default::default()
            },
        ];
        let track = |path: &str, title: &str| {
            music_entry(
                path,
                &format!("uuid-{title}"),
                MusicMetadata { title: title.to_string(), ..Default::default() },
            )
        };
        let film = |path: &str, title: &str| {
            MetadataCacheEntry::new(
                path.to_string(),
                123,
                456,
                MediaMetadata::Movie(MovieMetadata { title: title.to_string(), ..MovieMetadata::default() }),
            )
        };
        let show = series_entry(
            "/media/Show.S01E01.mkv",
            "series-uuid-nr",
            "Show",
            &[1],
            vec![
                episode("/media/Show.S01E01.mkv", 1, 1, "Top Episode"),
                episode("/media/private/Show.S01E02.mkv", 1, 2, "Private Episode"),
            ],
        );
        write_catalog(
            &temp,
            &[
                track("/media/Top Song.flac", "Top Song"),
                track("/media/private/Private Song.flac", "Private Song"),
                film("/media/Top Film.mkv", "Top Film"),
                film("/media/private/Private Film.mkv", "Private Film"),
                show,
            ],
        );
        let app_config = catalog_app_config(temp.path(), Some(library));
        let client = reqwest::Client::new();
        let titles = |groups: &[PlaylistGroup]| -> Vec<String> {
            let mut names: Vec<String> =
                groups.iter().flat_map(|g| g.channels.iter().map(|i| i.header.title.to_string())).collect();
            names.sort();
            names
        };

        let music_input = ConfigInput {
            name: Arc::from("music"),
            input_type: InputType::MusicLibrary,
            directories: vec![Arc::from("top")],
            ..ConfigInput::default()
        };
        let (groups, errors) = download_music_library_playlist(&client, &app_config, &music_input).await;
        assert!(errors.is_empty());
        assert_eq!(
            titles(&groups),
            ["Top Song"],
            "non-recursive top root must not emit the private subdirectory track"
        );

        let video_input = ConfigInput {
            name: Arc::from("video"),
            input_type: InputType::Library,
            directories: vec![Arc::from("top")],
            ..ConfigInput::default()
        };
        let (groups, errors) = download_library_playlist(&client, &app_config, &video_input).await;
        assert!(errors.is_empty());
        assert_eq!(
            titles(&groups),
            ["S01E01 - Top Episode", "Show", "Top Film"],
            "non-recursive top root must not emit private subdirectory movie or episode"
        );
    }

    #[tokio::test]
    async fn video_input_without_selection_ignores_recording_directories() {
        use shared::model::LibraryContentType;

        let temp = tempfile::tempdir().expect("tempdir");
        let mut library = enabled_library_config();
        library.scan_directories = vec![
            tuliprox_core::model::LibraryScanDirectory {
                enabled: false,
                path: "/media".to_string(),
                name: "movies".to_string(),
                content_type: LibraryContentType::Movie,
                recursive: true,
                ..Default::default()
            },
            tuliprox_core::model::LibraryScanDirectory {
                enabled: true,
                path: "/media".to_string(),
                name: "dvr".to_string(),
                content_type: LibraryContentType::Recording,
                recursive: true,
                ..Default::default()
            },
        ];
        let film = MetadataCacheEntry::new(
            "/media/Cached Film.mkv".to_string(),
            123,
            456,
            MediaMetadata::Movie(MovieMetadata { title: "Cached Film".to_string(), ..MovieMetadata::default() }),
        );
        write_catalog(&temp, &[film]);
        let app_config = catalog_app_config(temp.path(), Some(library));
        let client = reqwest::Client::new();
        let video_input =
            ConfigInput { name: Arc::from("video"), input_type: InputType::Library, ..ConfigInput::default() };
        let (groups, errors) = download_library_playlist(&client, &app_config, &video_input).await;
        assert!(errors.is_empty());
        assert!(
            groups.is_empty(),
            "a Recording directory alone must not expose the disabled directory catalog: {groups:?}"
        );
    }
}
