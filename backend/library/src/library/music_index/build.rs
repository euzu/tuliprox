use super::{
    letter_of, normalize_words, MusicAlbum, MusicArtist, MusicCover, MusicDir, MusicDiscSubtitle, MusicFolder,
    MusicGenre, MusicIndex, MusicLookups, MusicReplayGain, MusicScanDir, MusicTrack, MusicTrackTags, PositionSet,
    TrackTagStore,
};
use crate::library::{
    apply_folder_decision, apply_override_to_metadata_with_derived, derive_music_names_for_path, MediaMetadata,
    MetadataCacheEntry, MusicMetadata, TrackMetadataOverride, UNKNOWN_ALBUM, UNKNOWN_ARTIST,
};
use shared::model::LibraryContentType;
use std::{
    collections::{BTreeMap, BTreeSet, HashMap, HashSet},
    path::{Path, PathBuf},
    sync::Arc,
};

/// Shared strings are interned once per build so repeated artist,
/// album and genre names, suffixes and content types share one
/// allocation.
#[derive(Default)]
struct Interner {
    values: HashMap<String, Arc<str>>,
}

impl Interner {
    fn intern(&mut self, value: &str) -> Arc<str> {
        if let Some(existing) = self.values.get(value) {
            return Arc::clone(existing);
        }
        let owned: Arc<str> = Arc::from(value);
        self.values.insert(value.to_string(), Arc::clone(&owned));
        owned
    }
}

fn hash16(input: &str) -> String { blake3::hash(input.as_bytes()).to_hex().chars().take(16).collect() }

/// The stable track id for a file path. The music index and the per-target
/// music catalog both use this one function, so a path maps to the same id
/// on both sides.
pub fn track_id(path: &str) -> Arc<str> { Arc::from(format!("tr-{}", hash16(path))) }

fn album_key(mb_album_id: Option<&str>, album_artist: &str, album: &str) -> String {
    match mb_album_id {
        Some(id) => id.to_string(),
        None => format!("{}\0{}", album_artist.to_lowercase(), album.to_lowercase()),
    }
}

fn album_id(key: &str) -> Arc<str> { Arc::from(format!("al-{}", hash16(key))) }

fn artist_hash_input(name: &str, mb_artist_id: Option<&str>) -> String {
    mb_artist_id.map_or_else(|| name.to_lowercase(), ToString::to_string)
}

fn non_empty(value: &str) -> Option<&str> {
    let trimmed = value.trim();
    (!trimmed.is_empty()).then_some(trimmed)
}

fn mb_id(value: Option<&str>) -> Option<String> { value.and_then(non_empty).map(ToString::to_string) }

fn dedupe_names(names: Vec<String>) -> Vec<String> {
    let mut seen: HashSet<String> = HashSet::new();
    let mut result = Vec::new();
    for name in names {
        if seen.insert(name.to_lowercase()) {
            result.push(name);
        }
    }
    result
}

fn trimmed_names(values: &[String]) -> Vec<String> {
    values.iter().filter_map(|value| non_empty(value).map(ToString::to_string)).collect()
}

fn effective_artists(m: &MusicMetadata) -> Vec<String> {
    let listed = dedupe_names(trimmed_names(&m.artists));
    if !listed.is_empty() {
        return listed;
    }
    non_empty(&m.artist).map_or_else(Vec::new, |artist| vec![artist.to_string()])
}

fn effective_album_artists(m: &MusicMetadata, artists: &[String]) -> Vec<String> {
    let listed = dedupe_names(trimmed_names(&m.album_artists));
    if !listed.is_empty() {
        return listed;
    }
    if let Some(album_artist) = non_empty(m.album_artist.as_deref().unwrap_or_default()) {
        return vec![album_artist.to_string()];
    }
    artists.to_vec()
}

fn effective_genres(m: &MusicMetadata) -> Vec<String> {
    let listed = dedupe_names(trimmed_names(&m.genres));
    if !listed.is_empty() {
        return listed;
    }
    m.genre.as_deref().and_then(non_empty).map_or_else(Vec::new, |genre| vec![genre.to_string()])
}

fn title_fallback(path: &str) -> String {
    let file_name = Path::new(path).file_name().and_then(|name| name.to_str()).unwrap_or(path);
    match Path::new(file_name).file_stem().and_then(|stem| stem.to_str()) {
        Some(stem) if !stem.is_empty() => stem.to_string(),
        _ => file_name.to_string(),
    }
}

/// Cover precedence rank: custom art wins over embedded
/// thumbnails, folder art, and Deezer artwork last.
fn cover_rank(cover: &MusicCover) -> u8 {
    match cover {
        MusicCover::Custom(_) => 4,
        MusicCover::Thumbnail(_) => 3,
        MusicCover::Path(_) => 2,
        MusicCover::Deezer(_) | MusicCover::MusicBrainz(_) | MusicCover::ArtistImage(_) => 1,
    }
}

/// Keeps the highest-precedence cover seen so far; ties keep the
/// cover already held, so the first track or album wins its rank.
fn keep_best_cover(current: &mut Option<MusicCover>, candidate: &MusicCover) {
    if current.as_ref().is_none_or(|existing| cover_rank(candidate) > cover_rank(existing)) {
        *current = Some(candidate.clone());
    }
}

fn track_cover(m: &MusicMetadata, thumbnail_hash: Option<&str>) -> Option<MusicCover> {
    // A thumbnail hash wins over the stored path: embedded art lives
    // in the metadata storage, which can lie outside the scan roots.
    if let Some(hash) = thumbnail_hash.and_then(non_empty) {
        return Some(MusicCover::Thumbnail(Arc::from(hash)));
    }
    m.cover_path.as_deref().and_then(non_empty).map(|cover_path| MusicCover::Path(Arc::from(cover_path)))
}

/// One folder root candidate in scan directory order.
struct Root {
    path: PathBuf,
    name: String,
    recursive: bool,
    has_name_pattern: bool,
    name_pattern: String,
}

fn normalize_root(path: &str) -> PathBuf {
    let trimmed = path.trim();
    let source = if trimmed.is_empty() { "/" } else { trimmed };
    let mut normalized = PathBuf::new();
    for component in Path::new(source).components() {
        normalized.push(component.as_os_str());
    }
    if normalized.as_os_str().is_empty() {
        normalized.push("/");
    }
    normalized
}

/// Whether a root reaches a track path, with the scanner reach
/// rule from [`crate::library::scanner::root_covers_path`].
fn root_matches(root: &Root, path: &str) -> bool {
    crate::library::scanner::root_covers_path(&root.path, root.recursive, Path::new(path))
}

/// The longest matching root wins; ties keep scan order.
fn assign_root(roots: &[Root], path: &str) -> Option<usize> {
    let mut best: Option<usize> = None;
    for (position, root) in roots.iter().enumerate() {
        let depth = root.path.components().count();
        let deeper = best.is_none_or(|current| depth > roots[current].path.components().count());
        if root_matches(root, path) && deeper {
            best = Some(position);
        }
    }
    best
}

/// Folder name of a root: its directory name, or the last path
/// component when the directory carries no name.
fn root_folder_name(root: &Root) -> String {
    let name = root.name.trim();
    if name.is_empty() {
        folder_name(&root.path)
    } else {
        name.to_string()
    }
}

fn folder_name(root: &Path) -> String {
    root.file_name()
        .and_then(|name| name.to_str())
        .map_or_else(|| root.to_string_lossy().into_owned(), ToString::to_string)
}

struct ArtistBuild {
    id: Arc<str>,
    name: Arc<str>,
    mb_artist_id: Option<Arc<str>>,
    sort_track: Option<Arc<str>>,
    sort_album: Option<Arc<str>>,
    is_album_artist: bool,
    album_builds: HashSet<usize>,
}

struct AlbumBuild {
    id: Arc<str>,
    name: Arc<str>,
    album_sort: Option<Arc<str>>,
    mb_album_id: Option<Arc<str>>,
    mb_release_group_id: Option<Arc<str>>,
    album_artist: usize,
    folder_ids: BTreeSet<u32>,
    track_ids: Vec<usize>,
}

#[derive(Default)]
struct Builders {
    track_tags: BTreeMap<u32, MusicTrackTags>,
    interner: Interner,
    artists: Vec<ArtistBuild>,
    artist_by_key: HashMap<String, usize>,
    albums: Vec<AlbumBuild>,
    album_by_key: HashMap<String, usize>,
    genre_names: Vec<Arc<str>>,
    genre_by_key: HashMap<String, usize>,
}

impl Builders {
    fn new() -> Self { Self::default() }

    fn tags_at(&self, position: usize) -> Option<&MusicTrackTags> {
        u32::try_from(position).ok().and_then(|position| self.track_tags.get(&position))
    }

    fn artist_idx(
        &mut self,
        name: &str,
        mb_artist_id: Option<&str>,
        is_album_artist: bool,
        sort: Option<&str>,
        sort_is_album: bool,
    ) -> usize {
        let key = match mb_artist_id {
            Some(id) => format!("mb:{id}"),
            None => format!("n:{}", name.to_lowercase()),
        };
        if let Some(existing) = self.artist_by_key.get(&key).copied() {
            let build = &mut self.artists[existing];
            build.is_album_artist |= is_album_artist;
            if build.mb_artist_id.is_none() {
                build.mb_artist_id = mb_artist_id.map(Arc::from);
            }
            let slot = if sort_is_album { &mut build.sort_album } else { &mut build.sort_track };
            if slot.is_none() {
                *slot = sort.and_then(non_empty).map(Arc::from);
            }
            return existing;
        }
        let index = self.artists.len();
        let interned_name = self.interner.intern(name);
        self.artist_by_key.insert(key, index);
        self.artists.push(ArtistBuild {
            id: Arc::from(format!("ar-{}", hash16(&artist_hash_input(name, mb_artist_id)))),
            name: interned_name,
            mb_artist_id: mb_artist_id.map(Arc::from),
            sort_track: if sort_is_album { None } else { sort.and_then(non_empty).map(Arc::from) },
            sort_album: if sort_is_album { sort.and_then(non_empty).map(Arc::from) } else { None },
            is_album_artist,
            album_builds: HashSet::new(),
        });
        index
    }

    fn genre_idx(&mut self, name: &str) -> usize {
        let key = name.to_lowercase();
        if let Some(existing) = self.genre_by_key.get(&key).copied() {
            return existing;
        }
        let index = self.genre_names.len();
        let interned = self.interner.intern(name);
        self.genre_by_key.insert(key, index);
        self.genre_names.push(interned);
        index
    }
}

pub(super) fn build_index(
    entries: &[MetadataCacheEntry],
    scan_dirs: &[MusicScanDir],
    ignored_articles: &str,
    lookups: MusicLookups<'_>,
    overrides: &BTreeMap<String, TrackMetadataOverride>,
) -> MusicIndex {
    let articles_lower: Vec<String> = ignored_articles.split_whitespace().map(str::to_lowercase).collect();
    let sorted = sorted_music_entries(entries);
    let roots: Vec<Root> = scan_dirs
        .iter()
        .filter(|dir| matches!(dir.content_type, LibraryContentType::Music | LibraryContentType::Auto))
        .map(|dir| Root {
            path: normalize_root(&dir.path),
            name: dir.name.clone(),
            recursive: dir.recursive,
            has_name_pattern: dir.has_name_pattern(),
            name_pattern: dir.name_pattern.clone(),
        })
        .collect();
    let root_of: Vec<Option<usize>> = sorted.iter().map(|(_, entry)| assign_root(&roots, &entry.file_path)).collect();
    let (folders, folder_id_of_root) = build_folders(&roots, &root_of);

    let root_tuples: Vec<(PathBuf, bool, String)> =
        roots.iter().map(|root| (root.path.clone(), root.recursive, root.name_pattern.clone())).collect();
    let mut builders = Builders::new();
    let mut tracks: Vec<MusicTrack> = Vec::with_capacity(sorted.len());
    for (position, (metadata, entry)) in sorted.iter().enumerate() {
        // Tracks outside every enabled root stay out of the catalog.
        let Some(root) = root_of[position] else {
            continue;
        };
        let folder_id = folder_id_of_root.get(&root).copied();
        // A stored folder resolution refines the derived names
        // before grouping; tags still win inside the overlay.
        let owned_metadata = if lookups.deezer.folders.is_empty() || roots[root].has_name_pattern {
            None
        } else {
            lookups.deezer.folder_decision(&roots[root].path, Path::new(&entry.file_path)).map(|decision| {
                let mut refined = (*metadata).clone();
                let folders = relative_folder_names(&roots[root].path, &entry.file_path);
                let file_name = Path::new(&entry.file_path)
                    .file_name()
                    .map_or_else(String::new, |name| name.to_string_lossy().into_owned());
                apply_folder_decision(&mut refined, &folders, &file_name, decision);
                refined
            })
        };
        // An admin override wins over the tag-or-derived merge and
        // over the folder resolution, field by field.
        let track_override = overrides.get(&entry.file_path);
        let overridden_metadata;
        let effective = if let Some(override_) = track_override {
            let mut refined = owned_metadata.unwrap_or_else(|| (*metadata).clone());
            let derived = derive_music_names_for_path(Path::new(&entry.file_path), &root_tuples);
            apply_override_to_metadata_with_derived(&mut refined, override_, Some(&derived));
            overridden_metadata = refined;
            &overridden_metadata
        } else {
            owned_metadata.as_ref().unwrap_or(metadata)
        };
        let custom_cover = track_override.and_then(|override_| override_.cover_file.as_deref());
        // An override that names the genres, even with an empty list, must not gain the stored ones back.
        let genres_overridden = track_override.is_some_and(|override_| override_.genres.is_some());
        push_track(
            &mut builders,
            &mut tracks,
            entry,
            effective,
            folder_id,
            lookups,
            &TrackExtras { custom_cover, genres_overridden },
        );
    }

    let genre_names = sort_genres(&builders.genre_names, &mut tracks);
    let albums = finalize_albums(&builders, &tracks, &genre_names, lookups);
    let artists = finalize_artists(&builders, &albums, &articles_lower, lookups);
    let (dirs, folder_root_dirs) = build_dirs(&tracks, &folders, &roots);
    let search_strings = build_search(&tracks, &albums, &artists);
    let genre_by_name: HashMap<Arc<str>, usize> =
        genre_names.iter().enumerate().map(|(index, name)| (Arc::from(name.to_lowercase().as_str()), index)).collect();
    let genres = build_genres(&genre_names, &tracks, &albums);

    MusicIndex {
        track_tags: Arc::new(TrackTagStore::Memory(builders.track_tags)),
        track_by_id: tracks.iter().enumerate().map(|(index, track)| (Arc::clone(&track.id), index)).collect(),
        album_by_id: albums.iter().enumerate().map(|(index, album)| (Arc::clone(&album.id), index)).collect(),
        artist_by_id: artists.iter().enumerate().map(|(index, artist)| (Arc::clone(&artist.id), index)).collect(),
        dir_by_id: dirs.iter().enumerate().map(|(index, dir)| (Arc::clone(&dir.id), index)).collect(),
        tracks,
        albums,
        artists,
        dirs,
        genres,
        folders,
        folder_root_dirs,
        genre_by_name,
        track_search: search_strings.tracks,
        album_search: search_strings.albums,
        artist_search: search_strings.artists,
        built_at_ms: 0,
        ignored_articles: ignored_articles.to_string(),
        partial: false,
    }
}

/// Folder names below `root` holding one file, for the folder
/// resolution overlay. Empty outside the root.
fn relative_folder_names(root: &Path, file_path: &str) -> Vec<String> {
    let path = Path::new(file_path);
    let Some(parent) = path.parent() else { return Vec::new() };
    let Ok(relative) = parent.strip_prefix(root) else { return Vec::new() };
    relative
        .components()
        .filter_map(|component| match component {
            std::path::Component::Normal(part) => Some(part.to_string_lossy().into_owned()),
            _ => None,
        })
        .collect()
}

fn sorted_music_entries(entries: &[MetadataCacheEntry]) -> Vec<(&MusicMetadata, &MetadataCacheEntry)> {
    let mut music: Vec<(&MusicMetadata, &MetadataCacheEntry)> = entries
        .iter()
        .filter_map(|entry| match &entry.metadata {
            MediaMetadata::Music(metadata) => Some((metadata, entry)),
            _ => None,
        })
        .collect();
    music
        .sort_by(|(_, left), (_, right)| left.file_path.cmp(&right.file_path).then_with(|| left.uuid.cmp(&right.uuid)));
    music.dedup_by(|(_, next), (_, prev)| next.file_path == prev.file_path);
    music
}

fn build_folders(roots: &[Root], root_of: &[Option<usize>]) -> (Vec<MusicFolder>, HashMap<usize, u32>) {
    let mut used: HashSet<usize> = HashSet::new();
    for root in root_of.iter().flatten() {
        used.insert(*root);
    }
    let mut folders = Vec::new();
    let mut folder_id_of_root: HashMap<usize, u32> = HashMap::new();
    for (position, root) in roots.iter().enumerate() {
        // The id is the scan root position, so it stays stable when
        // an empty root gains its first track. Empty roots keep
        // their position but stay out of the folder list.
        let folder_id = u32::try_from(position + 1).unwrap_or(u32::MAX);
        folder_id_of_root.insert(position, folder_id);
        if !used.contains(&position) {
            continue;
        }
        folders.push(MusicFolder {
            id: folder_id,
            name: Arc::from(root_folder_name(root)),
            path: Arc::from(root.path.to_string_lossy().as_ref()),
        });
    }
    (folders, folder_id_of_root)
}

fn dedupe_indices(indices: Vec<usize>) -> Vec<usize> {
    let mut seen: HashSet<usize> = HashSet::new();
    let mut result = Vec::new();
    for index in indices {
        if seen.insert(index) {
            result.push(index);
        }
    }
    result
}

fn resolve_track_artists(
    builders: &mut Builders,
    m: &MusicMetadata,
    artist_names: &[String],
    album_artist_names: &[String],
) -> (Vec<usize>, Vec<usize>) {
    let mb_track_artist = mb_id(m.mb_artist_id.as_deref());
    let mb_album_artist_explicit = mb_id(m.mb_album_artist_id.as_deref());
    // An album credit inferred from the track artist reuses its id.
    // An explicit distinct album artist keeps its own id.
    let album_credit_inferred = mb_album_artist_explicit.is_none()
        && album_artist_names
            .first()
            .zip(artist_names.first())
            .is_some_and(|(album_name, track_name)| album_name.eq_ignore_ascii_case(track_name));
    let mb_album_artist =
        mb_album_artist_explicit.or_else(|| if album_credit_inferred { mb_track_artist.clone() } else { None });
    let artist_ids = dedupe_indices(
        artist_names
            .iter()
            .enumerate()
            .map(|(position, name)| {
                builders.artist_idx(
                    name,
                    if position == 0 { mb_track_artist.as_deref() } else { None },
                    false,
                    if position == 0 { m.artist_sort.as_deref() } else { None },
                    false,
                )
            })
            .collect(),
    );
    let album_artist_ids = dedupe_indices(
        album_artist_names
            .iter()
            .enumerate()
            .map(|(position, name)| {
                builders.artist_idx(
                    name,
                    if position == 0 { mb_album_artist.as_deref() } else { None },
                    true,
                    if position == 0 { m.album_artist_sort.as_deref() } else { None },
                    true,
                )
            })
            .collect(),
    );
    (artist_ids, album_artist_ids)
}

fn resolve_album(
    builders: &mut Builders,
    m: &MusicMetadata,
    folder_id: Option<u32>,
    album_artist_ids: &[usize],
    primary_album_name: &str,
) -> usize {
    let primary_album_artist = album_artist_ids.first().copied().unwrap_or(0);
    let album_name = non_empty(&m.album).unwrap_or(UNKNOWN_ALBUM);
    let mb_album = mb_id(m.mb_album_id.as_deref());
    let key = album_key(mb_album.as_deref(), primary_album_name, album_name);
    let album_idx = if let Some(existing) = builders.album_by_key.get(&key).copied() {
        existing
    } else {
        let index = builders.albums.len();
        builders.album_by_key.insert(key.clone(), index);
        builders.albums.push(AlbumBuild {
            id: album_id(&key),
            name: builders.interner.intern(album_name),
            album_sort: m.album_sort.as_deref().and_then(non_empty).map(Arc::from),
            mb_album_id: mb_album.as_deref().map(Arc::from),
            mb_release_group_id: mb_id(m.mb_release_group_id.as_deref()).map(Arc::from),
            album_artist: primary_album_artist,
            folder_ids: folder_id.into_iter().collect(),
            track_ids: Vec::new(),
        });
        index
    };
    if builders.albums[album_idx].album_sort.is_none() {
        builders.albums[album_idx].album_sort = m.album_sort.as_deref().and_then(non_empty).map(Arc::from);
    }
    if builders.albums[album_idx].mb_release_group_id.is_none() {
        builders.albums[album_idx].mb_release_group_id = mb_id(m.mb_release_group_id.as_deref()).map(Arc::from);
    }
    if let Some(folder_id) = folder_id {
        builders.albums[album_idx].folder_ids.insert(folder_id);
    }
    for album_artist_id in album_artist_ids {
        builders.artists[*album_artist_id].album_builds.insert(album_idx);
    }
    album_idx
}

/// The per-track inputs that come from an override rather than the tags.
struct TrackExtras<'a> {
    custom_cover: Option<&'a str>,
    genres_overridden: bool,
}

fn push_track(
    builders: &mut Builders,
    tracks: &mut Vec<MusicTrack>,
    entry: &MetadataCacheEntry,
    m: &MusicMetadata,
    folder_id: Option<u32>,
    lookups: MusicLookups<'_>,
    extras: &TrackExtras<'_>,
) {
    let custom_cover = extras.custom_cover;
    let genres_overridden = extras.genres_overridden;
    let mut artist_names = effective_artists(m);
    if artist_names.is_empty() {
        artist_names.push(UNKNOWN_ARTIST.to_string());
    }
    let mut album_artist_names = effective_album_artists(m, &artist_names);
    if album_artist_names.is_empty() {
        album_artist_names.push(UNKNOWN_ARTIST.to_string());
    }
    let (artist_ids, album_artist_ids) = resolve_track_artists(builders, m, &artist_names, &album_artist_names);
    let primary_album_name = album_artist_names.first().map_or(UNKNOWN_ARTIST, String::as_str);
    let album_idx = resolve_album(builders, m, folder_id, &album_artist_ids, primary_album_name);

    let facts = lookups.facts.album(primary_album_name, non_empty(&m.album).unwrap_or(UNKNOWN_ALBUM));
    let mut genres = effective_genres(m);
    if genres.is_empty() && !genres_overridden {
        genres.extend(facts.and_then(|facts| facts.genre.clone()));
    }
    let genre_ids = genres.iter().map(|name| builders.genre_idx(name)).collect::<Vec<_>>();
    let title_fallback_owned;
    let title: &str = if let Some(value) = non_empty(&m.title) {
        value
    } else {
        title_fallback_owned = title_fallback(&entry.file_path);
        &title_fallback_owned
    };
    let tags = MusicTrackTags {
        title_sort: m.title_sort.as_deref().and_then(non_empty).map(Arc::from),
        mb_track_id: mb_id(m.mb_track_id.as_deref()).map(Arc::from),
        mb_recording_id: mb_id(m.mb_recording_id.as_deref()).map(Arc::from),
        replay_gain: m.replay_gain.as_ref().map(|gain| MusicReplayGain {
            track_gain: gain.track_gain,
            track_peak: gain.track_peak,
            album_gain: gain.album_gain,
            album_peak: gain.album_peak,
        }),
        bpm: m.bpm,
        isrc: m.isrc.iter().filter_map(|value| non_empty(value).map(Arc::from)).collect(),
        comment: m.comment.as_deref().and_then(non_empty).map(Arc::from),
        lyrics_entry: m.lyrics.as_deref().and_then(non_empty).map(|_| Arc::from(entry.uuid.as_str())),
        lyrics_path: m.lyrics_path.as_deref().and_then(non_empty).map(Arc::from),
    };
    let track = MusicTrack {
        id: track_id(&entry.file_path),
        title: Arc::from(title),
        artist_ids,
        album_artist_ids,
        album_id: album_idx,
        album_name: builders.interner.intern(non_empty(&m.album).unwrap_or(UNKNOWN_ALBUM)),
        disc: m.disc,
        track_number: m.track,
        year: m.year.or_else(|| facts.and_then(|facts| facts.year)),
        genre_ids,
        duration_secs: m.duration_secs,
        path: Arc::from(entry.file_path.as_str()),
        cover: custom_cover.filter(|name| !name.is_empty()).map_or_else(
            || {
                track_cover(m, entry.thumbnail_hash.as_deref())
                    .or_else(|| {
                        lookups
                            .deezer
                            .track_cover(primary_album_name, non_empty(&m.album).unwrap_or(UNKNOWN_ALBUM), title)
                            .map(|file| MusicCover::Deezer(Arc::from(file)))
                    })
                    .or_else(|| {
                        facts
                            .and_then(|facts| facts.cover_file.as_deref())
                            .map(|file| MusicCover::MusicBrainz(file.into()))
                    })
            },
            |name| Some(MusicCover::Custom(Arc::from(name))),
        ),
        created: m.created,
        compilation: m.compilation,
        music_folder_id: folder_id,
        size_bytes: m.size_bytes,
        suffix: builders.interner.intern(&m.suffix),
        content_type: builders.interner.intern(&m.content_type),
        bit_rate_kbps: m.bit_rate_kbps,
        album_sort_name: m.album_sort.as_deref().and_then(non_empty).map(|name| builders.interner.intern(name)),
        disc_subtitle: m.disc_subtitle.as_deref().and_then(non_empty).map(|name| builders.interner.intern(name)),
    };
    if tags != MusicTrackTags::default() {
        if let Ok(position) = u32::try_from(tracks.len()) {
            builders.track_tags.insert(position, tags);
        }
    }
    builders.albums[album_idx].track_ids.push(tracks.len());
    tracks.push(track);
}

/// Sorts genres by name and rewrites track genre indices to match.
fn sort_genres(names: &[Arc<str>], tracks: &mut [MusicTrack]) -> Vec<Arc<str>> {
    let mut order: Vec<usize> = (0..names.len()).collect();
    order.sort_by_cached_key(|index| (names[*index].to_lowercase(), Arc::clone(&names[*index])));
    let mut remap = vec![0_usize; names.len()];
    for (new_index, old_index) in order.iter().enumerate() {
        remap[*old_index] = new_index;
    }
    for track in tracks.iter_mut() {
        for genre_id in &mut track.genre_ids {
            *genre_id = remap[*genre_id];
        }
    }
    order.iter().map(|index| Arc::clone(&names[*index])).collect()
}

fn build_genres(names: &[Arc<str>], tracks: &[MusicTrack], albums: &[MusicAlbum]) -> Vec<MusicGenre> {
    let mut genres: Vec<MusicGenre> =
        names.iter().map(|name| MusicGenre { name: Arc::clone(name), song_count: 0, album_count: 0 }).collect();
    for track in tracks {
        for genre_id in &track.genre_ids {
            genres[*genre_id].song_count += 1;
        }
    }
    for album in albums {
        for genre_id in &album.genre_ids {
            genres[*genre_id].album_count += 1;
        }
    }
    genres
}

/// The one disc default for ordering and disc subtitles alike.
const DEFAULT_DISC: u32 = 1;

fn track_order_key(track: &MusicTrack, tags: Option<&MusicTrackTags>) -> (u32, u32, String, Arc<str>) {
    (
        track.disc.unwrap_or(DEFAULT_DISC),
        track.track_number.unwrap_or(0),
        tags.and_then(|tags| tags.title_sort.as_ref()).unwrap_or(&track.title).to_lowercase(),
        Arc::clone(&track.path),
    )
}

fn finalize_albums(
    builders: &Builders,
    tracks: &[MusicTrack],
    genre_names: &[Arc<str>],
    lookups: MusicLookups<'_>,
) -> Vec<MusicAlbum> {
    builders
        .albums
        .iter()
        .map(|build| {
            let mut track_ids = build.track_ids.clone();
            track_ids.sort_by_cached_key(|index| track_order_key(&tracks[*index], builders.tags_at(*index)));
            let mut genre_counts: HashMap<usize, usize> = HashMap::new();
            let mut artist_set: BTreeSet<usize> = BTreeSet::new();
            let mut album_artist_set: BTreeSet<usize> = BTreeSet::new();
            let mut year: Option<u32> = None;
            let mut duration_secs: u64 = 0;
            let mut created: Option<i64> = None;
            let mut compilation = false;
            let mut cover: Option<MusicCover> = None;
            let mut disc_subtitles: Vec<MusicDiscSubtitle> = Vec::new();
            for track_id in &track_ids {
                let track = &tracks[*track_id];
                for genre_id in &track.genre_ids {
                    *genre_counts.entry(*genre_id).or_insert(0) += 1;
                }
                artist_set.extend(track.artist_ids.iter().copied());
                album_artist_set.extend(track.album_artist_ids.iter().copied());
                if let Some(track_year) = track.year {
                    year = Some(year.map_or(track_year, |current| current.max(track_year)));
                }
                duration_secs += u64::from(track.duration_secs.unwrap_or(0));
                created = Some(created.map_or(track.created, |current| current.min(track.created)));
                compilation |= track.compilation;
                if let Some(track_cover) = &track.cover {
                    keep_best_cover(&mut cover, track_cover);
                }
                if let Some(subtitle) = &track.disc_subtitle {
                    let disc = track.disc.unwrap_or(DEFAULT_DISC);
                    if !disc_subtitles
                        .iter()
                        .any(|existing| existing.disc == disc && existing.title.as_ref() == subtitle.as_ref())
                    {
                        disc_subtitles.push(MusicDiscSubtitle { disc, title: Arc::clone(subtitle) });
                    }
                }
            }
            let album_artist_name = builders.artists[build.album_artist].name.as_ref();
            let facts = lookups.facts.album(album_artist_name, build.name.as_ref());
            if cover.is_none() && !album_artist_name.eq_ignore_ascii_case(UNKNOWN_ARTIST) {
                cover = lookups
                    .deezer
                    .album_cover(album_artist_name, build.name.as_ref())
                    .map(|file| MusicCover::Deezer(Arc::from(file)));
            }
            let mut genre_ids: Vec<usize> = genre_counts.keys().copied().collect();
            genre_ids.sort_by_cached_key(|genre_id| {
                (
                    std::cmp::Reverse(genre_counts[genre_id]),
                    genre_names[*genre_id].to_lowercase(),
                    Arc::clone(&genre_names[*genre_id]),
                )
            });
            MusicAlbum {
                id: Arc::clone(&build.id),
                name: Arc::clone(&build.name),
                sort_name: build.album_sort.clone().unwrap_or_else(|| Arc::clone(&build.name)),
                album_artist_id: build.album_artist,
                artist_ids: artist_set.into_iter().collect(),
                album_artist_ids: album_artist_set.into_iter().collect(),
                year,
                genre_ids,
                song_count: track_ids.len(),
                duration_secs,
                created: created.unwrap_or(0),
                compilation,
                cover,
                disc_subtitles,
                music_folder_id: build.folder_ids.iter().next().copied(),
                music_folder_ids: build.folder_ids.iter().copied().collect(),
                mb_album_id: build.mb_album_id.clone(),
                mb_release_group_id: build
                    .mb_release_group_id
                    .clone()
                    .or_else(|| facts.and_then(|facts| facts.release_group_id.as_deref()).map(Arc::from)),
                track_ids,
            }
        })
        .collect()
}

fn finalize_artists(
    builders: &Builders,
    albums: &[MusicAlbum],
    articles_lower: &[String],
    lookups: MusicLookups<'_>,
) -> Vec<MusicArtist> {
    builders
        .artists
        .iter()
        .map(|build| {
            let sort_name: Arc<str> = if build.is_album_artist {
                build.sort_album.clone().or_else(|| build.sort_track.clone())
            } else {
                build.sort_track.clone().or_else(|| build.sort_album.clone())
            }
            .unwrap_or_else(|| Arc::clone(&build.name));
            let mut album_ids: Vec<usize> = build.album_builds.iter().copied().collect();
            album_ids.sort_by_cached_key(|index| {
                let album = &albums[*index];
                (album.year.is_none(), album.year.unwrap_or(0), album.name.to_lowercase(), Arc::clone(&album.id))
            });
            let mut cover: Option<MusicCover> = None;
            for index in &album_ids {
                if let Some(album_cover) = &albums[*index].cover {
                    keep_best_cover(&mut cover, album_cover);
                }
            }
            let mb_artist_id = build.mb_artist_id.clone().or_else(|| {
                let mut names = build.album_builds.iter().map(|index| albums[*index].name.as_ref());
                names.find_map(|album| lookups.facts.album(&build.name, album)?.artist_id.as_deref()).map(Arc::from)
            });
            let cover = cover.or_else(|| {
                (!build.name.eq_ignore_ascii_case(UNKNOWN_ARTIST))
                    .then(|| {
                        lookups
                            .deezer
                            .artist_cover(build.name.as_ref())
                            .map(|file| MusicCover::Deezer(Arc::from(file)))
                            .or_else(|| {
                                lookups
                                    .artist_images
                                    .artist_cover(build.name.as_ref(), mb_artist_id.as_deref())
                                    .map(|file| MusicCover::ArtistImage(Arc::from(file)))
                            })
                    })
                    .flatten()
            });
            MusicArtist {
                id: Arc::clone(&build.id),
                name: Arc::clone(&build.name),
                index_letter: letter_of(&sort_name, articles_lower),
                is_album_artist: build.is_album_artist,
                album_count: album_ids.len(),
                album_ids,
                cover,
                mb_artist_id,
                sort_name,
            }
        })
        .collect()
}

fn dir_chain(root: &Path, file_path: &str) -> Vec<PathBuf> {
    let path = Path::new(file_path);
    let parent = path.parent().unwrap_or(path);
    if parent.as_os_str().is_empty() || parent == root {
        return vec![root.to_path_buf()];
    }
    let relative = parent.strip_prefix(root).unwrap_or(parent);
    let mut chain = vec![root.to_path_buf()];
    let mut current = root.to_path_buf();
    for segment in relative.components() {
        current.push(segment.as_os_str());
        chain.push(current.clone());
    }
    chain
}

fn ensure_dir(
    dirs: &mut Vec<MusicDir>,
    by_path: &mut HashMap<(u32, PathBuf), usize>,
    path: &Path,
    parent: Option<usize>,
    music_folder_id: u32,
    folder_roots: &[PathBuf],
) -> usize {
    let key = (music_folder_id, path.to_path_buf());
    if let Some(existing) = by_path.get(&key).copied() {
        return existing;
    }
    let index = dirs.len();
    let path_text = path.to_string_lossy().into_owned();
    by_path.insert(key, index);
    // A path inside several folder roots gets one node and one id
    // per folder; every other path keeps the plain path hash. The
    // roots alone decide this, so adding a track in one folder
    // never changes the id of a node in another folder.
    let shared = folder_roots.iter().filter(|root| path.starts_with(root.as_path())).count() > 1;
    let id = if shared {
        format!("dr-{}", hash16(&format!("{music_folder_id}:{path_text}")))
    } else {
        format!("dr-{}", hash16(&path_text))
    };
    dirs.push(MusicDir {
        id: Arc::from(id),
        name: Arc::from(folder_name(path)),
        path: Arc::from(path_text.as_str()),
        parent_id: parent,
        music_folder_id,
        child_dir_ids: Vec::new(),
        track_ids: Vec::new(),
    });
    if let Some(parent_index) = parent {
        dirs[parent_index].child_dir_ids.push(index);
    }
    index
}

fn build_dirs(tracks: &[MusicTrack], folders: &[MusicFolder], roots: &[Root]) -> (Vec<MusicDir>, Vec<usize>) {
    // One reach rule can put files of one physical directory into
    // different folders, so a path below several folder roots gets
    // a separate node per folder. Every configured root counts,
    // also an empty one without a folder yet, so a folder gaining
    // its first track never rekeys a node of another folder.
    let folder_roots: Vec<PathBuf> = roots.iter().map(|root| root.path.clone()).collect();
    let mut dirs: Vec<MusicDir> = Vec::new();
    let mut by_path: HashMap<(u32, PathBuf), usize> = HashMap::new();
    let mut folder_root_dirs: Vec<usize> = Vec::with_capacity(folders.len());
    for folder in folders {
        let root_path = Path::new(folder.path.as_ref());
        let root_index = ensure_dir(&mut dirs, &mut by_path, root_path, None, folder.id, &folder_roots);
        dirs[root_index].name = Arc::clone(&folder.name);
        folder_root_dirs.push(root_index);
        for (track_index, track) in tracks.iter().enumerate() {
            if track.music_folder_id != Some(folder.id) {
                continue;
            }
            let chain = dir_chain(root_path, &track.path);
            let mut parent_index = root_index;
            for path in chain.iter().skip(1) {
                parent_index =
                    ensure_dir(&mut dirs, &mut by_path, path.as_path(), Some(parent_index), folder.id, &folder_roots);
            }
            dirs[parent_index].track_ids.push(track_index);
        }
    }
    for dir_index in 0..dirs.len() {
        let mut child_ids = dirs[dir_index].child_dir_ids.clone();
        child_ids.sort_by_cached_key(|index| (dirs[*index].name.to_lowercase(), Arc::clone(&dirs[*index].path)));
        dirs[dir_index].child_dir_ids = child_ids;
        let mut track_ids = dirs[dir_index].track_ids.clone();
        track_ids.sort_by_cached_key(|index| (tracks[*index].title.to_lowercase(), Arc::clone(&tracks[*index].path)));
        dirs[dir_index].track_ids = track_ids;
    }
    (dirs, folder_root_dirs)
}

fn search_text(parts: &[&str]) -> Arc<str> { Arc::from(normalize_words(&parts.join(" ")).join(" ").as_str()) }

struct SearchStrings {
    tracks: Vec<Arc<str>>,
    albums: Vec<Arc<str>>,
    artists: Vec<Arc<str>>,
}

fn build_search(tracks: &[MusicTrack], albums: &[MusicAlbum], artists: &[MusicArtist]) -> SearchStrings {
    let track_search = tracks
        .iter()
        .map(|track| {
            let mut parts: Vec<&str> = vec![&track.title];
            parts.extend(track.artist_ids.iter().map(|index| artists[*index].name.as_ref()));
            parts.push(&albums[track.album_id].name);
            search_text(&parts)
        })
        .collect();
    let album_search = albums
        .iter()
        .map(|album| {
            let mut parts: Vec<&str> = vec![&album.name];
            parts.extend(album.album_artist_ids.iter().map(|index| artists[*index].name.as_ref()));
            if !album.album_artist_ids.contains(&album.album_artist_id) {
                parts.push(&artists[album.album_artist_id].name);
            }
            search_text(&parts)
        })
        .collect();
    let artist_search = artists.iter().map(|artist| search_text(&[&artist.name, &artist.sort_name])).collect();
    SearchStrings { tracks: track_search, albums: album_search, artists: artist_search }
}

/// Album search texts of one per-target view, parallel to the index
/// albums: the view album name plus the album artists of its
/// visible tracks. Invisible albums carry an empty text.
#[must_use]
pub fn view_album_search_texts(index: &MusicIndex, albums: &[Option<MusicAlbum>]) -> Vec<Arc<str>> {
    let artists = &index.artists;
    let hidden: Arc<str> = Arc::from("");
    albums
        .iter()
        .zip(&index.album_search)
        .map(|(album, global)| match album {
            Some(album) => {
                let mut parts: Vec<&str> = vec![&album.name];
                parts.extend(album.album_artist_ids.iter().map(|index| artists[*index].name.as_ref()));
                if !album.album_artist_ids.contains(&album.album_artist_id) {
                    parts.push(&artists[album.album_artist_id].name);
                }
                shared_text(search_text(&parts), global)
            }
            None => Arc::clone(&hidden),
        })
        .collect()
}

/// Track search texts of one per-target view, parallel to the index
/// tracks: title and track artists plus the view album name of the
/// track's album. Invisible tracks carry an empty text.
#[must_use]
pub fn view_track_search_texts(
    index: &MusicIndex,
    albums: &[Option<MusicAlbum>],
    visible_tracks: &PositionSet,
) -> Vec<Arc<str>> {
    let artists = &index.artists;
    let hidden: Arc<str> = Arc::from("");
    index
        .tracks
        .iter()
        .zip(&index.track_search)
        .enumerate()
        .map(|(position, (track, global))| {
            if !visible_tracks.contains(position) {
                return Arc::clone(&hidden);
            }
            let mut parts: Vec<&str> = vec![&track.title];
            parts.extend(track.artist_ids.iter().map(|artist_id| artists[*artist_id].name.as_ref()));
            if let Some(Some(album)) = albums.get(track.album_id) {
                parts.push(&album.name);
            }
            shared_text(search_text(&parts), global)
        })
        .collect()
}

/// Keeps one copy of a text that the view and the index have in common.
fn shared_text(text: Arc<str>, global: &Arc<str>) -> Arc<str> {
    if text == *global {
        Arc::clone(global)
    } else {
        text
    }
}
