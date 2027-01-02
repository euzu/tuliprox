use super::RadioTrack;
use crate::model::Config;
use shared::{
    foundation::{Filter, ValueProvider},
    model::{
        LibraryContentType, PlaylistItem, PlaylistItemHeader, PlaylistItemType, StreamProperties,
        VideoStreamDetailProperties, VideoStreamProperties,
    },
    utils::{concat_path_leading_slash, unique_arc_str},
};
use std::path::{Path, PathBuf};
use tuliprox_library::library::{
    apply_override_to_entry_with_derived, apply_resolutions_to_entry, derive_music_names_for_path,
    load_folder_decisions, load_music_overrides, resolve_metadata_storage_path, root_covers_path, MediaMetadata,
    MetadataAsyncIter, MusicScanDir,
};

/// Reads the whole scanned music catalog: music entries under the
/// enabled Music and Auto scan roots.
pub(super) async fn load_music_catalog(config: &Config) -> Vec<RadioTrack> {
    let Some(library) = config.library.as_ref().filter(|library| library.enabled) else {
        return Vec::new();
    };
    let api_base_path =
        concat_path_leading_slash(config.web_ui.as_ref().and_then(|w| w.path.as_deref()).unwrap_or(""), "api/v1");
    let storage_path =
        resolve_metadata_storage_path(config.metadata_update.as_ref(), &config.storage_dir).join("library");
    let Ok(mut iter) = MetadataAsyncIter::try_new(&storage_path).await else {
        return Vec::new();
    };
    let roots: Vec<(PathBuf, bool, String)> = library
        .scan_directories
        .iter()
        .filter(|dir| dir.enabled && matches!(dir.content_type, LibraryContentType::Music | LibraryContentType::Auto))
        .map(|dir| (PathBuf::from(&dir.path), dir.recursive, dir.name_pattern.clone()))
        .collect();
    if roots.is_empty() {
        return Vec::new();
    }
    // Stored folder resolutions refine the artist and album the
    // station filters read as Group and Caption. Tags win inside
    // the overlay.
    // An unreadable override store yields no station tracks
    // instead of tag-based ones that ignore the edits.
    let Ok(overrides) =
        load_music_overrides(&resolve_metadata_storage_path(config.metadata_update.as_ref(), &config.storage_dir))
            .await
    else {
        return Vec::new();
    };
    let deezer_dir = resolve_metadata_storage_path(config.metadata_update.as_ref(), &config.storage_dir).join("deezer");
    let deezer_enabled = config.metadata_update.as_ref().is_some_and(|update| update.deezer.enabled);
    let folder_decisions = load_folder_decisions(&deezer_dir, deezer_enabled).await;
    let scan_dirs: Vec<MusicScanDir> = library
        .scan_directories
        .iter()
        .filter(|dir| dir.enabled && matches!(dir.content_type, LibraryContentType::Music | LibraryContentType::Auto))
        .map(|dir| MusicScanDir {
            path: dir.path.clone(),
            name: dir.name.clone(),
            content_type: dir.content_type,
            recursive: dir.recursive,
            name_pattern: dir.name_pattern.clone(),
        })
        .collect();
    let mut tracks = Vec::new();
    loop {
        let entry = match iter.try_next().await {
            Ok(Some(entry)) => entry,
            Ok(None) => break,
            Err(_) => return Vec::new(),
        };
        let entry = apply_resolutions_to_entry(&entry, &scan_dirs, &folder_decisions);
        let track_override = overrides.get(&entry.file_path);
        let derived = track_override.map(|_| derive_music_names_for_path(Path::new(&entry.file_path), &roots));
        let entry = apply_override_to_entry_with_derived(&entry, track_override, derived.as_ref());
        let MediaMetadata::Music(music) = &entry.metadata else { continue };
        let path = Path::new(&entry.file_path);
        if !roots.iter().any(|(root, recursive, _)| root_covers_path(root, *recursive, path)) {
            continue;
        }
        let artist = music.artist.trim().to_string();
        let album_artist = music
            .album_artist
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map_or_else(|| artist.clone(), str::to_string);
        let genre =
            if music.genres.is_empty() { music.genre.clone().unwrap_or_default() } else { music.genres.join(", ") };
        let cover_url =
            entry.thumbnail_hash.as_ref().map(|_| format!("{api_base_path}/library/thumbnail/{}", entry.uuid));
        tracks.push(RadioTrack {
            candidate_id: entry.uuid.clone(),
            path: path.to_path_buf(),
            artist,
            title: music.title.clone(),
            album: music.album.clone(),
            album_artist,
            genre,
            cover_url,
            duration_ms: u64::from(music.duration_secs.filter(|value| *value > 0).unwrap_or_default()) * 1000,
            track_no: music.track,
        });
    }
    tracks
}

/// Evaluates one station filter over catalog tracks with the music
/// field mapping: Title is the track title, Genre the genre text,
/// Url the file path, Group the album artist, and Caption the album
/// (carried in the name slot, which Caption matches against).
pub(super) fn filter_tracks(catalog: &[RadioTrack], filter: Option<&Filter>, _station_name: &str) -> Vec<RadioTrack> {
    let Some(filter) = filter else {
        return catalog.to_vec();
    };
    catalog
        .iter()
        .filter(|track| {
            let properties = Some(StreamProperties::Video(Box::new(VideoStreamProperties {
                name: unique_arc_str(track.title.as_str()),
                details: Some(VideoStreamDetailProperties {
                    genre: (!track.genre.is_empty()).then(|| unique_arc_str(track.genre.as_str())),
                    ..VideoStreamDetailProperties::default()
                }),
                ..VideoStreamProperties::default()
            })));
            let item = PlaylistItem {
                header: PlaylistItemHeader {
                    title: unique_arc_str(track.title.as_str()),
                    name: unique_arc_str(track.album.as_str()),
                    group: unique_arc_str(track.album_artist.as_str()),
                    url: track.path.to_string_lossy().into_owned().into(),
                    item_type: PlaylistItemType::LocalAudio,
                    additional_properties: properties,
                    ..PlaylistItemHeader::default()
                },
            };
            filter.filter(&ValueProvider { pli: &item, match_as_ascii: false })
        })
        .cloned()
        .collect()
}
