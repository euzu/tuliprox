# 📂 Local Media Library

Tuliprox is not limited to external IPTV providers. Through the **Library** module, it can recursively scan, catalog,
and
seamlessly integrate local movie and TV show collections (much like Plex or Jellyfin do) directly into the Xtream/M3U
outputs
for your IPTV clients.

## Core Features

* **Recursive Scanning:** Traverses directories looking for supported video formats (`.mkv`, `.mp4`, `.mov`, `.m4v`,
  `.webm`, etc.).
* **Auto-Classification:** Automatically detects whether a file is a Movie or a Series episode (e.g.,
  `Breaking.Bad.S01E01.mkv`) using the internal PTT (Parse Torrent Title) engine.
* **Multi-Source Metadata:** Reads Kodi/Jellyfin/Emby/Plex-compatible `.nfo` files. If no `.nfo` is present, it
  automatically queries the TMDB API for covers, plots, and cast.
* **Stable Virtual IDs:** Generates stable, deterministic UUIDs for local files, ensuring that channel/stream IDs in
  your IPTV client remain constant across updates.
* **Incremental Scans:** Uses file modification timestamps to only process new or altered files, ensuring extremely fast
  updates.
* **Visuals:** Local series episode backgrounds in the Playlist Explorer use direct TMDB still-image URLs for a rich UI
  experience.

---

## Configuration (`config.yml`)

You enable the library globally in the `library` block of your `config.yml`. The metadata caches and resolved TMDB data
are
physically stored inside `metadata_update.cache_path/library` (relative to your `storage_dir`).

```yaml
library:
  enabled: true
  scan_directories:
    - enabled: true
      path: "/media/movies"
      name: movies  # Optional; inputs select directories by this name (default: last path component)
      content_type: movie  # Forces everything in this folder to be treated as a movie
      recursive: true
    - enabled: true
      path: "/media/music"
      content_type: music
      # name_pattern: "{artist}/{album}/{track} - {title}"  # Optional; replaces name heuristics for music files
    - enabled: true
      path: "/media/shows"
      content_type: auto   # Uses PTT to guess S01E01 structures
      recursive: true
      follow_symlinks: true # Default; follows links to other drives or cloud mounts
  supported_vod_extensions:
    - "mp4"
    - "mkv"
    - "avi"
    - "mov"
    - "ts"
    - "m4v"
    - "webm"
  supported_audio_extensions:
    - "mp3"
    - "flac"
    - "m4a"
    - "aac"
    - "ogg"
    - "oga"
    - "opus"
    - "wav"
    - "wma"
    - "aiff"
    - "ape"
    - "wv"
  metadata:
    fallback_to_filename: true # Uses parsed filename details if TMDB/NFO fails
    read_existing:
      kodi: true
      plex: false
      jellyfin: false
    formats:
      - "nfo"
  playlist:
    movie_category: "Local Movies"
    series_category: "Local Shows"
    music_category: "Music"
  thumbnails:
    enabled: true
    width: 320
    height: 180
```

### Symlinks and cloud mounts

Media can live on another drive or a cloud mount (rclone, NFS, SMB) and be linked into a scan directory:

```text
/media/library/
  Movies/                            <- regular directory
  Shows -> /mnt/gdrive/Shows         <- symlinked directory
  Film.mkv -> /mnt/usb/Film.mkv      <- symlinked file
```

With `follow_symlinks: true` (default):

* The scanner follows symlinked files and directories. With `recursive: false`, symlinked directories are not entered.
* The catalog stores the link path, not the target path. The file extension of the link name decides whether a file
  is scanned.
* A symlinked file and its target are separate catalog entries when scan directories reach them under different
  paths. When overlapping `auto`, `movie`, `series`, or `music` directories reach the same path, the file is
  cataloged once, from the innermost directory (`recording` directories stay separate from that selection, so an
  overlapping DVR directory never hides an ordinary catalog entry).
* Directory loops (`Shows/loop -> ..`) are detected; every directory is scanned once.
* A dangling link, for example while a cloud mount is offline, is logged and skipped. A scan before a target rebuild
  stops with an error instead, so an offline mount never removes entries from the catalog.
* Streaming serves a file when its link path lies inside the scan directory, wherever the target lies.

With `follow_symlinks: false`, the scanner skips symlinks. Streaming serves only files whose resolved path lies inside
the resolved scan directory. The scan directory itself may be a symlink in both modes. Folder-cover and lyrics
sidecar files follow the same rule: only regular files count, and a symlinked sidecar counts only when the deciding
scan directory follows symlinks. When several enabled directories sit at the same depth, discovery and serving
both take the last one in the config. A sidecar candidate whose target cannot be read keeps the stored sidecar
metadata for that scan instead of clearing it.
When scan directories are nested, the innermost enabled directory that contains a file decides which rule
applies. Only enabled scan directories take part in that choice and in serving: a file under a disabled
directory is not served unless an enabled parent directory also contains it. Disabling a nested scan directory
does not stop serving its files while an enabled parent directory contains them; the parent rule applies to
them instead. To stop serving a subtree, disable every enabled directory that contains it.

> **Security:** with `follow_symlinks: true`, anyone who can create files in a scan directory can make Tuliprox serve
> any file it can read that has a supported extension. Keep scan directories writable only by trusted users, or set
> `follow_symlinks: false`.

### Thumbnail Extraction

When TMDB posters are unavailable, Tuliprox can automatically extract a thumbnail
from the video file itself using `ffmpeg`. The extracted frame is cached and served
via a local API endpoint.

**Requires:** `ffmpeg` must be installed and available in the system `PATH`.

| Parameter | Type   | Default | Description                           |
|:----------|:-------|:--------|:--------------------------------------|
| `enabled` | Bool   | `false` | Enable automatic thumbnail extraction |
| `width`   | Number | `320`   | Output width in pixels (16:9)         |
| `height`  | Number | `180`   | Output height in pixels               |

Thumbnails are extracted at ~10 seconds into the video (falls back to 0s for short clips).
They are re-extracted automatically when the source file changes. Orphaned thumbnails
are cleaned up during each library scan.

Remote URL thumbnail extraction via HTTP range requests is not implemented yet.
That remains a future feature.

### Library Configuration Parameters

| Block / Parameter            | Type     | Default                                                                              | Description                                                                                                                                |
|:-----------------------------|----------|--------------------------------------------------------------------------------------|--------------------------------------------------------------------------------------------------------------------------------------------|
| `enabled`                    | Bool     | `false`                                                                              | Master switch to turn on the local media library feature.                                                                                  |
| **`scan_directories`**       | List     |                                                                                      | Folders to monitor for media files.                                                                                                        |
| ↳ `enabled`                  | Bool     | `true`                                                                               | Allows temporarily disabling specific folders from being scanned.                                                                          |
| ↳ `path`                     | String   |                                                                                      | The absolute or relative path to your media directory.                                                                                     |
| ↳ `name`                     | String   | last component                                                                       | Unique name inputs select this directory by. Default: last component.                                                                      |
| ↳ `content_type`             | Enum     | `auto`                                                                               | Classification mode. Options: `auto`, `movie`, `series`, `recording`, `music`.                                                             |
| ↳ `recursive`                | Bool     | `true`                                                                               | If true, Tuliprox crawls all subdirectories within the specified path.                                                                     |
| ↳ `follow_symlinks`          | Bool     | `true`                                                                               | Follows symlinked files and directories. See "Symlinks and cloud mounts".                                                                  |
| ↳ `name_pattern`             | String   |                                                                                      | Optional music file name pattern, e.g. `{artist}/{album}/{track} - {title}`. Empty derives from folders and files. See Music names below.  |
| `supported_vod_extensions`   | List     | `mp4`, `mkv`, `avi`, `mov`, `ts`, `m4v`, `webm`                                      | Video extensions to scan. Case and dot are ignored. The old key `supported_extensions` still loads as an alias.                            |
| `supported_audio_extensions` | List     | `mp3`, `flac`, `m4a`, `aac`, `ogg`, `oga`, `opus`, `wav`, `wma`, `aiff`, `ape`, `wv` | Audio extensions cataloged as music tracks. Case and dot are ignored. An extension in both lists is a config error.                        |
| **`metadata`**               | Object   |                                                                                      | Configuration for metadata resolution and fallback logic.                                                                                  |
| ↳ `fallback_to_filename`     | Bool     | `true`                                                                               | Uses the parsed filename if NFO or TMDB metadata is unavailable.                                                                           |
| ↳ `read_existing.kodi`       | Bool     | `true`                                                                               | Reads Kodi-compatible `.nfo` files located alongside the media.                                                                            |
| ↳ `read_existing.plex`       | Bool     | `true`                                                                               | Attempts to read Plex-specific metadata formats.                                                                                           |
| ↳ `read_existing.jellyfin`   | Bool     | `true`                                                                               | Attempts to read Jellyfin-specific metadata formats.                                                                                       |
| ↳ `formats`                  | List     | `[]`                                                                                 | List of metadata output formats (e.g., `nfo` to write Kodi-compatible files).                                                              |
| **`playlist`**               | Object   |                                                                                      | Controls how library items appear in the resulting IPTV playlist.                                                                          |
| ↳ `movie_category`           | String   | `Local Movies`                                                                       | The category name assigned to movies in M3U/Xtream outputs.                                                                                |
| ↳ `series_category`          | String   | `Local TV Shows`                                                                     | The category name assigned to TV shows in M3U/Xtream outputs.                                                                              |
| ↳ `music_category`           | String   | `Music`                                                                              | Fallback group for music tracks without an album artist in generated outputs.                                                              |
| `max_radio_transcodes`       | Int      | `4`                                                                                  | Maximum concurrent radio station encoders. See [Radio Stations](./radio.md).                                                               |
| `max_channel_transcodes`     | Int      | `2`                                                                                  | Maximum concurrent TV channel encoders. See [TV Channels](./tv-channels.md).                                                               |

*Note: For TMDB enrichments to work, `metadata_update.tmdb.enabled: true` must be set!*

### Music names from folders, files and patterns

Embedded tags always win. For tracks without usable tags, names derive from the folder and file name.
Underscores become spaces, space runs collapse, and trailing separators are stripped; full Unicode is kept.
Folder names used as artist or album get CamelCase word splitting for display (`DarioMoreno` shows as
`Dario Moreno`). With two or more folders the last folder is the album and the one before it the artist.
With a single folder the rules run in this order:

1. The file stem starts with the folder name (compared without spaces or underscores, case folded): the
   folder is the artist, the rest of the stem is the title, and the album stays unknown.
   Example: `NukhetDuru/Nukhet_DuruKapildim_Gitti.mp3` gives artist `Nukhet Duru`, title `Kapildim Gitti`.
2. The stem has an artist/title separator (` - ` or ` – `, also written `_-_`): artist and title come
   from the stem and the folder is the album.
   Example: `Nilufer/Muzeyyen_Senar_-_NiluferDalgalandim_Da_Duruldum_.mp3` gives artist `Muzeyyen Senar`,
   album `Nilufer`, title `NiluferDalgalandim Da Duruldum`.
3. Otherwise the folder is the album, the title is the normalized file stem, and the artist stays unknown.
   Example: `Guncel/Aleyna_Tilki_Sir.mp3` gives album `Guncel`, title `Aleyna Tilki Sir`.

With the Deezer lookup enabled (`metadata_update.deezer`), a folder whose files land on rule 3 is resolved
once per folder in the background job, before the artwork pass. Up to five tracks of the folder vote: when a
strict majority matches there with the folder as artist, the folder becomes the artist for all its rule-3
tracks and each track's album comes from its own strict hit (unknown without one). Otherwise the folder name
is searched as an album title; a strict title match keeps the folder as the album and takes the album artist
from the hit. Below both thresholds nothing changes. The decision is cached per folder below the metadata
cache path and recomputed only when a file is added or renamed in the folder, or after a miss older than
`cache_days`. Embedded tags always win over a resolution, field by field. Example: `DarioMoreno/Ah_Canim_Sevgilim.mp3`
resolves to artist `Dario Moreno` when the sampled tracks match on Deezer.

A scan directory can set `name_pattern` to replace these heuristics for its music files. The pattern matches
the folders below the scan directory plus the file stem, one pattern component per path component. Tokens are
`{artist}`, `{album}`, `{albumartist}`, `{year}`, `{track}`, `{disc}`, `{title}` and `{ignore}`; all other
text matches literally. For example `{artist}/{album}/{track} - {title}` on `Someone/Collection/03 - Song.mp3`
gives artist `Someone`, album `Collection`, track `3`, title `Song`. Invalid patterns fail config load with an
error naming the pattern and the defect (unclosed `{`, unknown token, empty token, empty path component, or
adjacent tokens without a literal between them, which the matcher could not split).
A file the pattern does not match keeps unknown artist and album with the normalized stem as title.

Older configs may carry known audio extensions (for example `mp3`) in the VOD list, under the old
`supported_extensions` key or the new one. On load, prepare removes them from the VOD list with one warning that
names them and says they belong to `supported_audio_extensions`. They are not added to a custom audio list
automatically; with the default audio list they are already present there. A file is a music track when its
extension is in `supported_audio_extensions` and a video file when it is in `supported_vod_extensions`; the
directory `content_type` still applies on top of that.

---

### Integration as an Input (`source.yml`)

To make your local movies visible in your M3U/Xtream targets, you attach the library as a standard `input` of
`type: library`
in your `source.yml`:

```yaml
# In source.yml
inputs:
  - name: my_local_library
    type: library
    enabled: true

sources:
  - inputs:
      - my_local_library
      - my_iptv_provider
    targets:
      - name: mixed_target
        filter: 'Group ~ ".*"'
        output:
          - type: xtream
```

In this setup, the target `mixed_target` now merges the Live-TV channels from your IPTV provider and your local `.mkv`
movies
into a single, clean Xtream API output for the client. The local files bypass the Reverse Proxy routing and stream
directly off
your disk when requested by the IPTV player!

The `library` input emits only movies and series. For music tracks there is a second input type,
`type: music_library`, which reads the same catalog and emits only the music tracks from it. Both inputs use the
same library scan, the same no-URL configuration and the same rescan action in the Web UI. A music track becomes a
playlist item with the track title as its title, `Artist - Title` as its name (the title alone without an artist),
the album artist as its group (`music_category` when the track has none), the joined genres and the year. The
album name stays in the item description for display. The item streams the local file like a movie item. Filters
and mapping see these values, so a target can take only part of the music, for example with `Genre ~ "Jazz"`,
`Url ~ "/music/kids/.*"` or `Url ~ ".*/Kind of Blue/.*"` for one album folder. Attach `music_library` to a target
to put its tracks in that target's outputs, and leave it out to keep music out.

```yaml
# In source.yml
inputs:
  - name: my_music_library
    type: music_library
    enabled: true
```

Both input types can limit themselves to named scan directories with `directories`. Without the list (or with an
empty one) the input emits the files of every enabled directory, as before. With a list it emits only the catalog
entries whose files lie under one of the named directories. The names must exist under
`library.scan_directories`; an unknown name fails the config with an error naming the input and the directory.
A name may carry a `${env:...}` reference; the config saves resolve it for the check. A source save keeps the
placeholder only when the request itself contains it; the Web UI source editor currently sends the resolved
directory names, so saving a source through the Web UI writes the resolved name.
`directories` on any other input type is a config error too. An input whose selected directories are all disabled
(or, without a list, when no directory is enabled) emits nothing; catalog entries stay untouched, so re-enabling
a directory restores them on the next update. The `content_type` of a directory gates the input kind on top of
the selection: a `music_library` input reads only `music` and `auto` directories, a `library` input never reads
a `music`-only or `recording` directory. A directory with `recursive: false` reaches only the files directly
inside it, so an input does not emit subdirectory files through it (a nested directory the input also selects
still emits its own files). A series can hold episodes from several directories: the input keeps the episodes
under its directories and drops the series only when none remain. An input with a directory selection always
carries its own copy of a series, with only its episodes, under an id derived from the series and the input name,
so two inputs on different directories of one series publish two series entries instead of overwriting each other,
and the id stays the same when an episode file joins or leaves a directory the input does not select. An input
without a selection keeps the series id. Renaming or removing
a named directory in the
library config is rejected while an input still selects it, with an error naming the input and the directory.
The main config save and the sources save read the saved counterpart file with `${env:...}` placeholders resolved,
so an env-named directory matches a literal selection and the other way round. When the counterpart file exists
but cannot be read or parsed, the save is rejected and nothing is written; only a missing counterpart file falls
back to the running config.

```yaml
# In source.yml: only the jazz collection as music, only the movies directory as video
inputs:
  - name: my_music_library
    type: music_library
    enabled: true
    directories: [music]
  - name: my_local_library
    type: library
    enabled: true
    directories: [movies]
```

Scans catalog only what enabled inputs consume. A directory used only by `library` inputs catalogs only video
files, one used only by `music_library` inputs only audio files (the `content_type` of the directory still
applies on top), and a directory no enabled input uses is not scanned at all. Skipping only skips work: the
catalog entries of an unscanned directory, or of a kind the directory `content_type` allows but no enabled
input consumes, stay untouched, scanned and enriched metadata included, and
the next scan with a consumer again is the normal incremental scan, not a full rescan. Only a force rescan or
a directory removed from `library.scan_directories` removes catalog entries like a deleted directory. With no
`library` or `music_library` input enabled there is no scan. Media files whose path is not valid UTF-8 are
skipped during discovery with one warning per file and counted as skipped in the scan result without creating a
catalog entry. A directory alias with a path that is not valid UTF-8 is skipped with one warning and does not
count as a skipped file. In the music API, a music folder carries the name
of its scan directory. Two rules keep scans simple when something changes or fails midway:

* **Classification changes reclassify the directory once, without dropping entries first.** Each scan directory
  stores a fingerprint of everything that decides a file's kind there: the two extension lists and the directory
  `content_type`. When the next scan finds a different fingerprint, every file of that directory skips the
  unchanged shortcut and is re-derived under the current lists, so a file that moved from the audio list to the
  video list becomes a movie or a series episode in place of its track row. Scan directories that share one path
  store one applied fingerprint per directory name, so a change to one of them reclassifies only the media kinds
  that directory routes and only kinds an enabled input consumes below that directory, and a disabled or
  unconsumed sibling keeps its pending fingerprint without blocking the others. Incomplete tracking follows
  each directory's reach and the media kinds its `content_type` routes: a processing failure below a recursive
  directory keeps that directory's old fingerprint, but a non-recursive sibling on the same path that never
  reaches the failed file, and a sibling that routes only the other media kind, can still complete, while every
  directory that reaches the failed file for its kind stays pending; a failed replacement or deletion also
  keeps the old row's kind pending. A stale row of the old kind is
  removed only after its replacement row was written, and a row whose re-derivation fails (for example without
  metadata resolution) stays as it was. Each directory stores its new fingerprint only when the scan covered it
  completely for every media kind its `content_type` allows; a frozen directory, an allowed but unconsumed
  kind, or a processing or storage error keeps its old fingerprint, so the next scan retries. Entries of a kind
  the `content_type` allows but no enabled input consumes in that scan always stay, also under a fingerprint
  change. A kind the `content_type` excludes loses protection from that directory, though an overlapping
  directory that reaches the path and allows the kind without consuming it (or is disabled) can still protect
  the row; when no overlapping directory protects it, its rows are replaced or removed like entries of a
  consumed kind (except when discovery failed and froze the directory, or when re-derivation of the replacement
  row failed), and the fingerprint can complete. If a scanned series group would merge (or split) stored series
  rows and any of those owner rows is protected by an unconsumed kind or a frozen directory, the merge is
  deferred: no new series row is written in that scan and the stored owner rows stay as they are until a scan
  consumes every involved kind cleanly, which writes the merged row and retires obsolete rows after the
  replacement commits. Moving an extension between the video and audio lists, or changing a `content_type`,
  therefore reclassifies unchanged files on the next scan, and a file that leaves a series gets its own id. The
  first scan on an existing catalog only stores the fingerprints, without a reclassification.
* **A failed listing freezes the directory for removals.** When discovery of a directory or subdirectory below
  a scan directory fails (for example it is unreadable or missing), the scan logs each failed path once,
  reports an error, and keeps every entry of that directory as stored: nothing is removed, merged or renamed,
  series rows stay unchanged, and a stored row of another kind is never reused or replaced in place. The freeze
  follows the directory reach: a directory with `recursive: false` freezes only the files directly inside it, so
  a healthy nested directory below it keeps scanning and updating. New files
  are still added, a readable file whose kind changed writes under a new id beside the stored row (the next
  clean scan retires the old row when the old kind is no longer protected; allowed but unconsumed kinds stay
  protected), and movie and track files of the same kind that the scan read successfully
  still update. The next scan with complete listings applies removals for rows that are no longer protected.

Deleting the first episode of a series keeps the series with its remaining episodes under the same id.

---

&nbsp;

## Additional Information

### Content Classification

The MediaClassifier logic respects the `content_type` defined for configured directories.

* **auto** (default): Uses auto-detection to determine if a file is a movie or a series based on filename patterns (e.g.
  `S01E01`). Audio files are cataloged as music tracks.
* **music**: Catalogs only audio files (extensions in `supported_audio_extensions`; the default list is `mp3`,
  `flac`, `m4a`, `aac`, `ogg`, `oga`, `opus`, `wav`, `wma`, `aiff`, `ape`, `wv`) as music tracks with artist,
  album and title from tags or folder and file names. Music tracks are served over the Subsonic/OpenSubsonic
  API and, through a `music_library` input, can
  also feed a target's outputs; see [Music API](./music-api.md).
* **movie**: Forces all files to be classified as movies, overriding any auto-detection results.
* **series**: Forces classification as a series. If episode/season patterns are detected in the filename (e.g.
  `S02E05`), those values are used.  
  If no pattern is found, the file is still classified as a series with **season 1** and an **auto-incremented episode
  number**  
  (starting at 1, in file scan order).

### Triggering Scans (CLI & API)

By default, the library scan can be automated using standard Cron syntax under the `schedules:` block (
`type: LibraryScan`).
However, you can also force it manually.

**Manual Scans via CLI (Command Line):**

```bash
# Incremental Delta-Scan (Only processes new/modified files)
./tuliprox --scan-library

# Ignores the cache and forces TMDB/PTT to re-evaluate ALL local files
./tuliprox --force-library-rescan
```

**Via REST API (e.g., triggered from a post-download script like Radarr/Sonarr):**

```http
POST /api/v1/library/scan
Content-Type: application/json
Authorization: Bearer <TULIPROX_API_TOKEN>

{"force_rescan": false}
```

**Status Polling:**

```http
GET /api/v1/library/status
```

Returns JSON information about the number of detected files, errors, and the progress of the background scan.

### Database Inspection (DBX/DBM/DBE)

If you need to verify the internal database content for troubleshooting:

```bash
./tuliprox --dbx /opt/tuliprox/data/all_channels/xtream/video.db
./tuliprox --dbm /opt/tuliprox/data/all_channels/m3u.db
./tuliprox --dbe /opt/tuliprox/data/all_channels/xtream/epg.db
