# Music API (Subsonic / OpenSubsonic)

Tuliprox serves a Subsonic/OpenSubsonic-compatible music API under `/rest/*` over the audio files in your local
library. Music clients such as Symfonium, Feishin, Tempo, Amperfy, DSub, Ultrasonic and Substreamer can browse the
catalog, stream and download tracks, read cover art and lyrics, and keep per-user playlists, stars, ratings and play
queues. `/rest` is off until you enable it under `subsonic.enabled`; the Web UI music tab and its JSON API
work without the switch, as long as a target carries a `music_library` input and a `subsonic` output.

The server URL in the client is the Tuliprox base URL (for example `http://tuliprox-host:8901`). The API itself lives
at `/rest`; every endpoint answers both `/rest/<name>` and `/rest/<name>.view`, on GET and on POST with a
form-urlencoded body. Responses use the Subsonic envelope (`status`, `version`, `type`, `serverVersion`,
`openSubsonic`) in XML by default, JSON with `f=json`, or JSONP with `f=jsonp` and a `callback` parameter.

## Setup

For the Web UI music tab two parts are needed: a library scan directory for the music files, and a user who may
use the music API and whose target carries a `music_library` input and a `subsonic` output. The `subsonic:` block
in `config.yml` is only needed to switch on `/rest` for client apps and to change music settings. Without the
block the settings take their defaults, and the music catalog is still built whenever a target carries a
`subsonic` output next to a music input.

### 1. Library scan directory

Add a scan directory with `content_type: music` under `library:` in `config.yml` (see
[Local Media Library](./local-library.md)). Directories with `content_type: auto` (the default) also catalog audio
files: `auto` classifies by file extension. Each scan directory keeps its own `enabled`, `recursive` and
`follow_symlinks` settings.

The video and audio extensions are configured in two separate lists under `library:` in `config.yml`. The
default `supported_vod_extensions` list is `mp4`, `mkv`, `avi`, `mov`, `ts`, `m4v`, `webm`. The default
`supported_audio_extensions` list is `mp3`, `flac`, `m4a`, `aac`, `ogg`, `oga`, `opus`, `wav`, `wma`, `aiff`,
`ape`, `wv`. Extension matching ignores case and a leading dot. The old key `supported_extensions` still loads
as an alias of `supported_vod_extensions`, and new files are written with the new key.

A file becomes a music track when its extension is in `supported_audio_extensions`; a file with an extension
in `supported_vod_extensions` is a video file. Adding an extension to the VOD list does not make it a track,
and removing an audio extension from `supported_audio_extensions` removes those files from the catalog. An
extension in both lists is a config error that names the extension.

Older configs may carry known audio extensions (for example `mp3`) in the VOD list. On load they are removed
from that list with one warning that names them and says they belong to `supported_audio_extensions`. They are
not added to a custom audio list automatically; the default audio list already contains them.

Run a library scan after adding the directory (schedule, CLI `--scan-library`, or the library scan API). The music
catalog is built from the scan result and is rebuilt after every scan.

The same catalog also feeds targets through an input of type `music_library` in `source.yml`. That input emits
only the music tracks, as playlist items with the track title, `Artist - Title` as the name, the album artist as
the group, the genres and the year; the album name stays in the item description. Target filters and mapping see
these values, so a target can receive only part of the music library, for example one album folder with
`Url ~ ".*/Kind of Blue/.*"`. The `library` input stays reserved for movies and series. Both inputs can limit
themselves to named scan directories with `directories: [name, ...]` in `source.yml` (see
[Local Library](./local-library.md)); without the list they cover every enabled directory. A music folder in this
API carries the name of its scan directory.

The catalog a user sees in this API is the music of the user's target: the tracks of the `music_library` input in
that target after the target's filters ran. Browse, search and list answers hold only those tracks, and album
song counts and durations, artist album counts and genre counts come from the visible tracks only. Split the
music per target with filters, for example `Genre ~ "Jazz"` for one target and a directory-limited input
(`directories: [kids]`) for another. A target without a `music_library` (or `music_radio`) input, or without a
`subsonic` output, gives its users an empty catalog: empty folder, album, artist and genre lists, and no errors.
The target catalog is written by each target run, so a freshly added input serves its tracks after the next run of
that target.

Every endpoint that takes an id checks the caller's target: `getSong`, `getAlbum`, `getArtist`, `getMusicDirectory`
(directory, album and artist ids), `stream`, `download`, `getCoverArt` (track, album, artist and directory ids),
`getLyrics` and `getLyricsBySongId`, `star` and `unstar`, `setRating`, `scrobble` in both submission modes, the song
lists of `createPlaylist` and `updatePlaylist`, `savePlayQueue` and `savePlayQueueByIndex`, `createBookmark` and
`deleteBookmark`, and the id inputs of `getSimilarSongs`, `getSimilarSongs2` and `getTopSongs`. An id outside the
user's target answers exactly like an unknown id: Subsonic error 70 on the XML and JSON endpoints, and the same HTTP
status as an unknown id on the binary routes. Write endpoints store nothing for such an id; `unstar` and
`deleteBookmark` answer ok, as they do for unknown ids, and keep the hidden entry. Readers of per-user state filter
invisible entries on output without deleting them: the starred lists, `getPlaylists` (song counts and durations count
visible tracks only), `getPlaylist`, the play queues (the current entry and its index follow the shown entries) and
`getBookmarks`. A public playlist of another user is filtered by the viewer's target, and `getNowPlaying` shows only
entries whose track is visible to the viewer; the stars, ratings and play counts on those entries are always the
viewer's own, never the playing user's. Web player playback appears in `getNowPlaying` like the playback of every
other Subsonic client: a signed-in music user whose target carries the track sees the Web listener's username, the
track, and the approximate start time. The Web player section below describes the sharing in full.
Hidden entries stay stored and reappear unchanged when the target
carries the tracks again, for example after a filter change and the next target run.

One protocol limit applies to `updatePlaylist`: its `songIndexToRemove` values count the entries as currently
visible to the caller. If track visibility changed, or another client changed the playlist, since the client
read it, an index can remove a different entry than intended. Clients that remove songs by index should re-read
the playlist right before the update.

### 2. The `subsonic:` block

The block is optional. Without it every setting below takes its default; `enabled` also stays `false`, so `/rest`
stays off while the Web UI music API keeps serving the catalog.

| Field                     | Type   | Default                                | Meaning                                                                                                                         |
|:--------------------------|:-------|:---------------------------------------|:--------------------------------------------------------------------------------------------------------------------------------|
| `enabled`                 | Bool   | `false`                                | Serve `/rest` for client apps; while disabled, every `/rest` request answers 404. Gates `/rest` only.                           |
| `legacy_plaintext_auth`   | Bool   | `false`                                | Accept plain-text password auth (`p=`). See Authentication below.                                                               |
| `ignored_articles`        | String | `The El La Los Las Le Les Die Der Das` | Space-separated articles stripped from the front of sort names for the index letter. An empty value disables stripping.         |
| `transcoding`             | Bool   | `true`                                 | Transcode streams with ffmpeg when a client asks for another format or a lower bit rate. `false` always serves the stored file. |
| `max_transcodes`          | Int    | `4`                                    | Maximum concurrent ffmpeg transcodes. Must be at least 1.                                                                       |
| `scrobbling.listenbrainz` | Block  | `enabled: false`                       | ListenBrainz forwarding. See Scrobbling below.                                                                                  |
| `scrobbling.lastfm`       | Block  | `enabled: false`                       | Last.fm forwarding. See Scrobbling below.                                                                                       |
| `artist_images`           | Block  | all fields unset                       | Artist images from TheAudioDB and fanart.tv. See Artist images below.                                                           |

### 3. User access

A user may use the `/rest` music API only when all of these hold:

* `subsonic.enabled` is `true` (only for `/rest`; the Web UI music API below does not need the switch).
* The resolved player feature `music` is on for the user. Set `player_features.music: true` on the user or on the
  user's plan in `api-proxy.yml`; explicit user values override plan values. Unset on the user inherits the
  plan value; off only when neither the user nor the plan sets it.
* The account passes the normal proxy-user checks (active, not expired, plan resolvable, filter valid) and has a
  target.
* The user's target has run at least once. For the track catalog it must also contain a
  `music_library` input; without one the user gets an empty catalog in every list answer, while a
  `music_radio`-only target still serves stations only.
* The user's `network_access` rules allow the client address (see Authentication).

Optionally set a per-user `subsonic_password` on the user (`user[].credentials[].subsonic_password` in
`api-proxy.yml`, or in the user form in the Web UI). It is trimmed, and a blank value counts as unset. Its semantics
are described under Authentication.

Each account also carries a stable `music_id` (`user[].credentials[].music_id`) that keys its music state. Accounts
created through the API or the Web UI get a generated one (a `music_id` sent with the create request is ignored) and
keep it across updates and renames; you normally never edit it, and an update keeps the stored id or assigns one when
the account has none yet. Two accounts must not share one `music_id`; a save that tries answers with a config error.
At startup, every account without a `music_id` gets a generated one assigned and persisted (see Per-user data). An
account without a `music_id` has no music state access until then: the music API answers not authorized and the log
tells the operator to restart or save the account once, while its IPTV access is unaffected.

### Full example

In `config.yml`:

```yaml
library:
  enabled: true
  scan_directories:
    - path: "/media/music"
      content_type: music
      recursive: true

subsonic:
  enabled: true
  legacy_plaintext_auth: false
  ignored_articles: "The El La Los Las Le Les Die Der Das"
  transcoding: true
  max_transcodes: 4
  scrobbling:
    listenbrainz:
      enabled: true
      api_url: "https://api.listenbrainz.org"
    lastfm:
      enabled: true
      api_key: "${env:LASTFM_API_KEY}"
      api_secret: "${env:LASTFM_API_SECRET}"
  artist_images:
    theaudiodb_api_key: "${env:THEAUDIODB_API_KEY}"
    fanart_api_key: "${env:FANART_API_KEY}"
    cache_days: 30
```

In `api-proxy.yml`:

```yaml
user:
  - target: main
    credentials:
      - username: joe
        password: secret
        subsonic_password: "generated-music-password"
        player_features:
          music: true
```

In `source.yml`, attach the music input to the same target and add a `subsonic` output to that target. The user
then sees exactly the tracks that survive the target pipeline; split them there with filters:

```yaml
# In source.yml
inputs:
  - name: my_music_library
    type: music_library
    enabled: true
sources:
  - inputs: [my_music_library]
    targets:
      - name: main
        output:
          - type: subsonic
```

The `subsonic` output is a marker with no settings and writes no playlist file. It is required: without it the
music APIs serve an empty catalog for the target. A target whose inputs are only `music_library` inputs may
not carry an IPTV output (`xtream`, `m3u`, `strm`, `hdhomerun`); a target with only a `music_radio` input may
carry IPTV outputs as well, because its stations are live channels in those outputs. Mixed targets with both
music and IPTV inputs may combine every output kind. A target takes at most one `subsonic` output.

### Setup in the Web UI

Every setting above is also available in the Web UI. Config pages open read-only; switch them to edit mode with the
lock button at the top right and save when you are done.

1. **Scan directory:** Settings > Config > tab "Library". Add a scan directory and set its content type to "Music"
   (or keep "Auto"), then run a library scan as described in step 1.
2. **API settings:** Settings > Config > tab "Subsonic music API". This page holds the `subsonic:` block in tabs:
   the **General** tab has "Enabled", "Legacy plaintext auth", "Ignored articles", "Transcoding" and
   "Max. transcodes"; the **Scrobbling** tab has the ListenBrainz and Last.fm sections. The first-run setup wizard
   has a **Subsonic** step directly after the **Library** step with the same fields.
3. **User access:** Settings > User, open a user with "Edit" in the row menu.
   * "Music API password" sets the optional `subsonic_password`. "Generate" creates a random password in the
     browser, "Clear" removes it. Save the user to apply it.
   * Under "Player features", set "Music" to "Enabled", or leave it on "Inherit from plan".
   * Settings > Plans has the same "Music" switch for all members of a plan.
   * In the source editor, attach a `music_library` input and a `subsonic` output to the user's target and run
     the target once. The user sees the music that survives that target's filters; without the input or without
     the output the catalog is empty.
4. **Scrobbling per user:** Settings > User, row menu > "Music scrobbling". Here you store the user's ListenBrainz
   token and connect or disconnect Last.fm (see Scrobbling). The entry is shown whenever music is usable (through
   the Web UI or the Subsonic REST switch) and only to admins with write access to users, so turning the REST
   switch off cannot hide the disconnect for a connection the Web player still forwards to.

After that, enter the Tuliprox base URL, the username and the music password (or the normal password) in the music
client, as described under Client setup tips.

## Authentication

Clients sign in with the Subsonic parameters `u` (username) plus one of three mechanisms. `getOpenSubsonicExtensions`
needs none; `tokenInfo` accepts only `apiKey`.

* **Token + salt (all clients):** `t` is the hex MD5 of the music secret followed by the salt `s`. The music secret
  is the user's `subsonic_password` when set, otherwise the normal user password. This is the mechanism every
  current client supports; prefer it.
* **`apiKey`:** the bare music password as `apiKey`, on its own. It works only when the user has a `subsonic_password`
  set; without one there is nothing for it to match. Sending `apiKey` together with any of `u`, `p`, `t` or `s` mixes
  mechanisms and answers error 43 (multiple conflicting authentication mechanisms); the server finds the user from
  the key alone.
* **Legacy plain text:** `p=` with the password in plain text, or `enc:` followed by the hex-encoded password.
  Accepted only with `subsonic.legacy_plaintext_auth: true`; otherwise the server answers error 42. The `p=` value
  lands in URLs, proxy logs and browser history, so it exposes the password wherever those logs go. Enable it only
  for a client that has no token support, and never on a server reachable from an untrusted network.

Music password semantics:

* When `subsonic_password` is set, the music API accepts only it (by token, by `apiKey`, or by legacy `p=`). The
  normal password then fails on `/rest` for that user.
* When it is unset, the normal user password works for music by token (and by legacy `p=` when enabled).
* The music password never grants IPTV access. The Xtream, M3U and player APIs keep using the normal password only.
  Radio stations of such a user stream through the signed `/rest/stream` route, so `getInternetRadioStations`
  never exposes the normal password to a music-only caller.

Errors inside the envelope: 40 for a wrong username or secret (the two cases are indistinguishable), 44 for an invalid
`apiKey`, and 50 when the credential was correct but the account may not use the API (inactive or expired account,
unresolved plan, invalid filter, missing `music` feature, denied network access, or no target).

The per-user `network_access` rules apply to the music API exactly as they do to the proxy APIs, including the GeoIP
unavailable policy. Failed sign-ins are throttled per username and client address (and per `apiKey`): the first three
failures are free, then each further failure adds a delay that doubles from 2 seconds up to 15 minutes. A successful
sign-in clears the counters.

Run the server behind HTTPS (see [Reverse Proxy](./reverse-proxy.md)). Token auth does not put the password itself on
the wire, but stream URLs and any legacy `p=` value are still visible to anyone who can read the traffic.

## Library layout and tags

Tracks are grouped by album artist and album. Files without usable tags take their names from the folder and file
names, because tags win over derived names:

* Layout: `Artist/Album/01 - Title.flac` or a single album folder under the scan directory. Disc folders (`CD1`,
  `CD 2`, `Disc 3`) below the scan directory belong to the album in the parent folder and give the disc number.
  A scan directory that itself carries a disc name (for example `disk1`) stays the album folder for tracks
  directly inside it and never resolves to the folder above it.
* Album folders may carry a year: `2001 - Album`, `Album (2001)` or `Album [2001]`.
* File names: `01 - Title`, `01 - Artist - Title` or `Artist - Title`. A leading number of 1 to 3 digits followed by
  `-` is the track number. Underscores in folder and file names read as spaces, and CamelCase folder names are
  split into words for display.
* Single folder: when the file stem starts with the folder name (compared without spaces or underscores, case
  folded), the folder is the artist and the rest is the title with no album; with an artist/title separator
  (` - `, ` – ` or `_-_`) in the stem, artist and title come from the stem and the folder is the album;
  otherwise the folder is the album and the stem is the title. When the Deezer lookup is enabled
  (`metadata_update.deezer`), the role of a folder whose files all land on that third case is resolved once per
  folder before the artwork pass: sampled tracks vote whether the folder is the artist (then each track takes
  its album from its own strict Deezer hit) or the album (then the album artist comes from the album search);
  below the match threshold nothing changes. Tags always win over the resolved names, field by field.
  A scan directory `name_pattern`
  (`{artist}/{album}/{track} - {title}` and similar) replaces these heuristics for its files; see
  [Local Library](./local-library.md).
* Without any of these hints the artist is `Unknown Artist`, the album is `Unknown Album`, and the title is the file
  name without extension.

Tags are read with ffprobe (`format.tags` first, then the audio stream tags). Read are: title, artist, album artist
(`album_artist` or `albumartist`, falling back to the artist), album, track (`3` or `3/12`), disc, year (`date` or
`year`), genre, compilation (tag `compilation`, `tcmp` or `cpil` set to `1` or `true`, or an album artist of
`Various Artists`), the sort tags (`titlesort`, `artistsort`, `albumsort` and the album artist sort tag), MusicBrainz
IDs (release track, recording, album, artist, album artist and release group), ReplayGain track and album gain and
peak (with R128 gain as fallback), disc subtitle, BPM, ISRC, comment, and embedded lyrics (capped at 64 KiB).
Technical values (duration, bit rate, sample rate, bit depth, channels, file size) come from the probe too.

The multi-value tags `artists`, `albumartists` and `genre` (plus ISRC) split on `;` and on NUL, trimmed and
de-duplicated. Without a multi-value artist tag, the single artist value is used.

Cover art precedence: a folder image in the album folder wins over embedded art. Folder names, matched without
regard to case and in this order: `cover.jpg`, `cover.png`, `folder.jpg`, `folder.png`, `front.jpg`, `front.png`.
Embedded art is extracted once per album folder during the scan and stored with the library thumbnails. Without
`size`, `getCoverArt` serves the source image as stored; with `size` (clamped to 16 to 2048) it serves a JPEG scaled
to that size. Scaled covers are cached on disk next to the library thumbnails; the cache is capped at 512 MiB and
evicts the oldest files first. Responses carry an ETag and `Cache-Control: private, no-cache`, so unchanged
covers answer 304 after revalidation. When the optional Deezer artwork lookup is enabled
(`metadata_update.deezer`), albums and artists without any of this art get a downloaded Deezer image instead, and
with the MusicBrainz lookup (`metadata_update.musicbrainz`) albums get a cover from the Cover Art Archive;
see [Metadata Update](./metadata-update.md). In the Web UI, albums, artists and tracks without any image show a
generated cover instead. Subsonic clients keep getting no `coverArt` id for those.

Lyrics: `getLyrics` answers plain text from the embedded lyrics first, else from the `.lrc` sidecar (same file stem
in the same folder, extension matched without regard to case). `getLyricsBySongId` answers structured lines: synced
lines with millisecond starts from the `.lrc` file (including its artist, title and offset tags), plus an unsynced
entry from the embedded text when present. Sidecar reads are capped at 1 MiB.

## Endpoints

All endpoints below need sign-in except `getOpenSubsonicExtensions`; `tokenInfo` needs `apiKey` on its own.

System:

| Endpoint                    | Purpose                                   |
|:----------------------------|:------------------------------------------|
| `ping`                      | Handshake; answers the envelope only.     |
| `getLicense`                | A valid, far-future license.              |
| `getOpenSubsonicExtensions` | The OpenSubsonic extensions listed below. |
| `tokenInfo`                 | The username behind an `apiKey`.          |

Browsing, search and lists:

| Endpoint                              | Purpose                                        |
|:--------------------------------------|:-----------------------------------------------|
| `getMusicFolders`                     | The scan directories as music folders.         |
| `getIndexes`                          | Folder tree index (for folder clients).        |
| `getMusicDirectory`                   | One folder with its tracks and subfolders.     |
| `getArtists`                          | All artists (ID3 view).                        |
| `getArtist`                           | One artist with its albums.                    |
| `getAlbum`                            | One album with its songs.                      |
| `getSong`                             | One track.                                     |
| `getGenres`                           | All genres with song and album counts.         |
| `getAlbumList`                        | Album list (legacy view).                      |
| `getAlbumList2`                       | Album list with all list types.                |
| `getRandomSongs`                      | Random tracks.                                 |
| `getSongsByGenre`                     | Tracks of one genre.                           |
| `search2`                             | Search artists, albums and songs.              |
| `search3`                             | Search artists, albums and songs (index view). |
| `getArtistInfo`, `getArtistInfo2`     | Similar artists, MusicBrainz id (see below).   |
| `getAlbumInfo`, `getAlbumInfo2`       | MusicBrainz id (see below).                    |
| `getSimilarSongs`, `getSimilarSongs2` | Songs for an artist radio (see below).         |
| `getTopSongs`                         | Most popular songs of an artist (see below).   |

Playlists, user data and playback state:

| Endpoint                                           | Purpose                                                   |
|:---------------------------------------------------|:----------------------------------------------------------|
| `getPlaylists`                                     | Own playlists plus public playlists of other users.       |
| `getPlaylist`                                      | One playlist (own, or public from another user).          |
| `createPlaylist`                                   | Create a playlist, optionally with songs.                 |
| `updatePlaylist`                                   | Rename, recomment or replace the songs of a playlist.     |
| `deletePlaylist`                                   | Delete a playlist.                                        |
| `star`, `unstar`                                   | Star or unstar artists, albums and songs.                 |
| `getStarred`, `getStarred2`                        | Starred artists, albums and songs.                        |
| `setRating`                                        | Rate 0 to 5; 0 clears the rating.                         |
| `scrobble`                                         | Record a play (submission) or a now-playing note.         |
| `getNowPlaying`                                    | What users are playing right now, incl. Web playback.     |
| `getPlayQueue`, `savePlayQueue`                    | The saved play queue.                                     |
| `getPlayQueueByIndex`, `savePlayQueueByIndex`      | Play queue by index (extension).                          |
| `getBookmarks`, `createBookmark`, `deleteBookmark` | Bookmarks on tracks.                                      |
| `getUser`                                          | The signed-in user and its folder list. Own account only. |
| `getScanStatus`                                    | Whether a scan runs, and the visible track count.         |
| `startScan`                                        | Always answers error 50; scans do not start over `/rest`. |

Media:

| Endpoint            | Purpose                                               |
|:--------------------|:------------------------------------------------------|
| `stream`            | Stream a track (raw or transcoded, see below).        |
| `download`          | Download the stored file; never transcodes.           |
| `getCoverArt`       | Cover image for an artist, album, track or folder id. |
| `getLyrics`         | Plain lyrics by artist and title.                     |
| `getLyricsBySongId` | Structured (synced) lyrics by track id.               |

Advertised OpenSubsonic extensions (`getOpenSubsonicExtensions`, version 1 each): `formPost`,
`apiKeyAuthentication`, `songLyrics`, `transcodeOffset`, `indexBasedQueue`. `transcodeOffset` is included
only when `transcoding` is enabled.

Endpoints answered with HTTP 501 (after sign-in, plain text, no envelope): the podcast endpoints
(`getPodcasts`, `getNewestPodcasts`, `refreshPodcasts`, `createPodcastChannel`, `deletePodcastChannel`,
`deletePodcastEpisode`, `downloadPodcastEpisode`, `getPodcastEpisode`), `jukeboxControl`, the share endpoints
(`getShares`, `createShare`, `updateShare`, `deleteShare`), the internet radio endpoints
(`createInternetRadioStation`, `updateInternetRadioStation`,
`deleteInternetRadioStation`), and the user administration endpoints (`createUser`, `updateUser`, `deleteUser`,
`changePassword`, `getUsers`, `getAvatar`).

Endpoints answered with HTTP 410 (removed from the spec, will not be implemented): `search`, `getChatMessages`,
`addChatMessage`, `getVideos`, `getVideoInfo`, `getCaptions`, `hls`.

Artist info, similar songs and top songs use the lookups of `metadata_update.deezer.similar_artists` and
`metadata_update.lastfm` (see [Metadata Update](./metadata-update.md)). They read stored data only and return only
artists and songs that are in the library and visible for the user:

* `getArtistInfo` and `getArtistInfo2` answer the similar artists (`count`, default 20) and the MusicBrainz id from the
  file tags or the MusicBrainz lookup. `includeNotPresent` has no effect. With `metadata_update.lastfm` enabled the
  answer also has the biography and `lastFmUrl`. Similar artists then come from both lookups: first in the order of
  Last.fm, then the ones only Deezer names.
* `getSimilarSongs` and `getSimilarSongs2` take an artist, album or song id and mix random songs of the artist and its
  similar artists. When these are too few, songs of the same genre follow. Without the lookup only the artist and the
  genre count, so an artist radio works in every library.
* `getTopSongs` takes `artist` (the name) or `id` and answers the songs of the artist that are in the library, most
  popular first. Without the lookup the list is empty.
* `getAlbumInfo` and `getAlbumInfo2` answer the MusicBrainz id of the album.

Unknown artist, album or song ids answer error 70 as usual.

## Streaming and transcoding

Raw streams serve the stored file through the shared local-file path: HTTP Range requests answer 206 with
`Content-Range`, HEAD answers with GET headers and no body, and the normal connection accounting applies (the
user's connection limits, priorities and stream throttling decide before any byte is sent). Track files must sit
inside an enabled scan directory; a file outside the scan roots answers as not found.

`download` always serves the stored file and never transcodes, whatever `format` or `maxBitRate` the client sends.

`stream` transcodes with ffmpeg only when the plan below says so:

| Request                                                        | Answer                   |
|:---------------------------------------------------------------|:-------------------------|
| `download` (any parameters)                                    | Raw file                 |
| `subsonic.transcoding: false`, or ffmpeg not installed         | Raw file                 |
| `format=raw`                                                   | Raw file                 |
| No `format`, and no `maxBitRate` or the track bit rate fits it | Raw file                 |
| No `format`, track bit rate over `maxBitRate`                  | Transcode to MP3         |
| `format` equals the file suffix and the bit rate fits          | Raw file                 |
| Any other `format`                                             | Transcode to that format |

Transcode targets and default bit rates: `mp3` at 320 kbit/s, `aac` and `m4a` at 256 kbit/s (AAC in an ADTS
container), `opus` and `ogg` at 192 kbit/s (Opus in an Ogg container). An unknown format falls back to MP3 at
320 kbit/s. With `maxBitRate`, the target bit rate is the smaller of the requested rate and the format default,
floored at 32 kbit/s; without `maxBitRate` the format default applies.

`timeOffset` (seconds) starts a transcode at that position; raw streams ignore it. With
`estimateContentLength=true`, a transcode response carries a `Content-Length` estimated from the remaining duration
at the target bit rate. Transcoded streams have no Range support (`Accept-Ranges: none`) and stream from the start
(or from `timeOffset`).

At most `subsonic.max_transcodes` ffmpeg processes run at once. A request that finds every slot taken waits up to
5 seconds for a free slot; when none frees up it answers HTTP 503 with `Retry-After: 5`. Disconnecting a stream
releases its slot and its connection.

## Radio stations

A `music_radio` input defines stations that play the scanned music catalog as continuous live streams.
Each station has a name, an optional logo and filter, a walk order, an encoded format (`mp3` or `aac`), a
bitrate, and an idle behavior. Stations appear as live channels in the user target, in
`GET /api/v1/me/music/radio`, and in the Subsonic `getInternetRadioStations` endpoint. Listeners join at
the live edge and hear the current track; station encoders share the library `max_radio_transcodes` limit.

Routing decides from the source input and the original item URL, never from the mappable target URL, so a
target mapping that rewrites URLs cannot divert a station to a provider or turn a live item into a station.
See [Radio Stations](./radio.md) for the full reference, including the Web UI setup.
On reload, format and bitrate changes apply at the next track boundary while listeners stay connected. A
format change ends existing listener responses at that boundary because their content type changes; new
listeners join in the new format.

## Per-user data

Playlists, stars, ratings, play counts, the play queue and bookmarks are stored per user in one B+Tree database file
each: `<storage_dir>/subsonic/users/<hash>.db`, where `<hash>` is the hex BLAKE3 hash of the account state key
`music:<music_id>`. Only accounts with a `music_id` have music state. The state is kept
in memory while it is touched; a sweep task checks every 60 seconds and unloads a state that no read or write touched
for five minutes, flushing its changed records first, and the next access loads it again from disk. A flush writes
only the records that changed (one playlist edit writes its header plus the entry records it touched), debounced
about 2 seconds behind the last change and flushed on shutdown. A first creation builds the complete state in a
staging file beside the
database and moves that complete file onto the final name without replacing an existing file, then syncs the
containing directories of the storage directory, `subsonic`, `users` and the database itself before the flush
counts as written. The chain starts at the configured storage directory and syncs on every creation, whether the
directories already existed or this creation made them; ancestors above the storage directory are the operator's
provisioned path and are never synced. If syncing the storage directory's entry in its parent is denied, the
flush warns once and continues without that sync, because the operator provisioned the parent path. On Windows
there is no directory sync: the sync is a
no-op there, and the durability of the publication comes
from the write-through move instead. A failed directory sync stays pending for that database: the next flush
retries the bounded chain before acknowledging the state, even when no record changed, until the sync succeeds.
Live in-memory state wins: if a database appears at the path while the flush runs, the flush
reconciles that file to the live state, so records present only in the appearing file are removed and the live
records are written. A backup must be consistent: stop the source tuliprox before copying files under
`subsonic/users/`, or take an atomic filesystem snapshot of the database and its logs together. A copy made
while the source runs can combine pages from different database states while a transaction runs during the
copy, and the finished transaction may already have removed its log, so the copy alone cannot undo the
partial state. Stopping the source only before the restore does not protect a backup taken that way. Stop
tuliprox before restoring or replacing files under `subsonic/users/`; a file restored while it runs does
not govern the state. Restore a database together with its write-ahead log (`.wal`, and `.wal.tmp` when
present) as one set. Restore only the database file when the source had no pending `.wal` or `.wal.tmp` at
backup time: a database copied during a transaction or after a crash that was not recovered can hold
partially written pages, and only its pending log holds the before-images that undo them, so a
database-only restore from such a source can keep a partial transaction. If the source had a
pending `.wal` or `.wal.tmp` at backup time, restore that log with the database instead. Whether you
restore the log or not, first remove any `.wal` or `.wal.tmp` beside the target or move them aside and
keep them aside: a stale write-ahead log beside a different database is refused on load, and the account
stays unavailable until the stale log is removed.
Creation also refuses to publish beside a destination write-ahead log,
which stays in place. A failed staging write removes only its staging artifacts, and publication never copies
into the final name, so no partial database can appear there. Older JSON state files (`<hash>.json`) are ignored and not migrated. Because the
file also holds the scrobbling credentials, treat `storage_dir` as confidential. The users directory and
every database and write-ahead log file in it are owner-only (`0700`/`0600`) from creation.

Limits per user: 200 playlists with at most 5000 entries each (names up to 256 characters, comments up to 1024),
at most 50000 starred items, 50000 ratings and 50000 play stats, a play queue of at most 5000 entries, at most 1000
bookmarks, and the 1500 most recent counted plays. Ratings run from 0 to 5; 0 clears the rating. A
playlist with `public: true` is visible to other music users in `getPlaylists` and `getPlaylist`. Play counts grow
only on a scrobble submission (`submission=true`, the default); `submission=false` only sets the now-playing entry.
One `scrobble` call carries at most 500 track ids; a larger batch answers a generic error and counts nothing.

The now-playing list behind `getNowPlaying` is in memory only and is empty after a restart. It is shared between the
users of one catalog, as with every Subsonic client: Web player playback publishes into the same list, so another
signed-in music user whose target carries the track can see the Web listener's username, the track, and the
approximate start time, even when neither scrobbling provider is enabled. The Web player reports under the fixed
client name `tuliprox-web`, and rows are keyed by report origin as well as name, so its row is separate from the
row of a REST client that reports without a client name or under the same name and never replaces it. The
current-row check runs when a report is handed to the scrobbling providers: it forwards only while its row is
still the current row of its user, origin and client, so a newer report from the same client and origin keeps the
provider order even
when the older report waited on the connection load. Once a note is queued for a provider, the queue does
not check the row again: a newer report can replace the row, or the row can expire, while the note waits,
and the older note can still be sent, as with a Subsonic REST report.

A state file that does not decode is moved aside to `<file>.corrupt-<unix-seconds>` with a warning in the log, and the
user starts with empty state; the next flush then writes a fresh file instead of overwriting the corrupt one. Other
read errors fail the request and leave the file untouched. A pending write-ahead log without its main database file
fails the request the same way instead of loading empty state beside the log.

When an account is deleted through the API, the server also tries to delete its state database, its write-ahead log
and sidecars after any
in-flight write drained. That cleanup is best effort (see below), so a successful delete does not guarantee that the
file is gone. Deleting an account and creating one with the same username starts empty, because the new account gets
a new `music_id` and reads only its own key. Renaming an
account (same `music_id`, new username) keeps the state, as does a password change or a move to another target.
A request that authenticated before the deletion answers not authorized (error 50) when it resumes afterwards, on
reads and writes alike, and never sees the recreated account's state. A track file replaced on disk by a directory
or a fifo answers like an unknown id on `stream` and `download`, as it already did on `HEAD`.

At startup, after user database recovery and the store merge finished and the account list has been read completely
(config file and, when enabled, the user database), every account without a `music_id` gets a generated one. Only the
missing ids are filled in the store that owns the account (`api-proxy.yml`, or the user database while `use_user_db`
is on); every other field and row stays untouched, and when both stores hold the same account an existing id from
either side wins. No state file is moved. If persisting fails, the account stays without a `music_id` for this run
(the failure is logged), so it has no music state access and the migration retries at the next startup; if the
account list could not be read completely, the migration is skipped. A hand-written account added after startup
stays without a `music_id` until the next restart assigns one or the account is saved once through the API; a reload
does not assign missing music ids or move music state files, though it may still write other config files (for
example a migrated `plans.yml`).

State files are never deleted automatically, and a reload never deletes or moves them. Removing an account from the
config leaves its id-keyed file on disk, unreachable behind its random id; re-adding the account under the same
`music_id` loads it again. The one deletion is an explicit account delete through the API: it removes that account's
state database, its write-ahead log and sidecars after any in-flight write drained, best effort (a failure is logged and never fails the
delete), unless another account in the committed config still carries the same `music_id`, whose state the file then
is. A username may start with `music:`; it is just a username and only collides when two accounts share an id.
Startup still publishes such accounts, but every colliding account loses its music access (the music API
answers not authorized and the log names the accounts) until the collision is fixed, while saves and reloads keep
rejecting duplicates. Public playlist and now-playing listings only ever show configured accounts, under their
current username.

## Web UI music JSON API

The Web UI reads music through a JSON API under `/api/v1/me/music/*`, behind the same API user JWT as the rest of
`/api/v1/me/*`. It is internal to the Web UI: it serves the same per-target catalog and per-user state as `/rest`,
with the same visibility rules. The list routes below (home, albums, album, artists, artist, songs, genres, genre,
playlists, playlist detail, search and the queue page) stream their answers and answer CBOR instead of JSON on
`Accept: application/cbor`; both shapes decode to the same DTOs. Track, album, artist and playlist DTOs carry a
`cover_id`
(the album id when the album has a cover) plus a `cover_url` with a bound cover token at size 300 when a cover
exists; playback URLs come from the stream-url route below.

`GET /api/v1/me/capabilities` reports `music: true` only when the `music` player feature is on, the account carries
a `music_id`, and the user's target has a visible music catalog. Without a music id or a catalog the music routes
answer 404 with `{ "error": "music_not_available" }`.

The admin playlist explorer shows the same catalog for a chosen target. A music-only target opens the music view
directly; a mixed target shows Playlist and Music tabs. The explorer reads them from
`/api/v1/admin/music/{target}/*` behind the playlist read permission. The routes answer the same DTOs without any
per-user state, so stars, ratings and playlists are empty and playback runs under admin media tokens at
`/api/v1/admin-music/*`; the music view is read-only and writes nothing. A target without a `subsonic` output next
to a music input answers 404 with `{ "error": "music_not_available" }`.

Lists are server-paged with `offset` (default 0) and `limit` (default 50, maximum 500; a limit of 0 or a malformed
number answers 400, a larger limit clamps to 500) and answer `{ "items": [...], "total": <count before paging> }`:

| Route | Content | Sorts |
| :--- | :--- | :--- |
| `GET /api/v1/me/music/home` | Quick picks, listen again, forgotten favourites, recently added, top genres in one call | - |
| `GET /api/v1/me/music/albums` | Albums of the target | `name` (default), `artist`, `year`, `recent`, `frequent`, `random` |
| `GET /api/v1/me/music/albums/{id}` | Album with one `offset`/`limit` page of its visible tracks plus `tracks_total` | - |
| `GET /api/v1/me/music/artists` | Top-level artists of the target | - |
| `GET /api/v1/me/music/artists/{id}` | Artist with one page of its albums (`albums_offset`/`albums_limit`, default limit 500) and one page of its top tracks from the user's plays (`offset`/`limit`), plus `albums_total` and `top_tracks_total`. Top tracks count every visible track that credits the artist, guest credits included, most played first. `top_tracks_revision` is a token over the whole ranked top-track list; a paging client restarts the top list from offset zero when it changes between pages, even if the total stays the same, while album paging stays independent | - |
| `GET /api/v1/me/music/songs` | Tracks of the target | `title` (default), `artist`, `recent` |
| `GET /api/v1/me/music/genres` | Genres with counts from visible tracks and albums | - |
| `GET /api/v1/me/music/genres/{name}` | Genre with one page of its albums and songs | - |
| `GET /api/v1/me/music/playlists` | Own playlists plus public playlists of other users; `own=true` lists only the caller's own playlists (names, counts and revisions for pickers), `own=false` (and an unset `own`) lists own plus public, and any other `own` value answers 400 `invalid_own`; `total` and the page come from the same page-time recheck, so a playlist deleted or made private since the listing shrinks both | - |
| `GET /api/v1/me/music/playlists/{id}` | Playlist header fields plus `total` and one `items` page of its visible tracks, like the list envelope; `offset`/`limit` page the items (without a `limit` the default page of 50 tracks answers) | - |
| `GET /api/v1/me/music/search?q=` | Songs, albums and artists per section, each section one page | - |
| `GET /api/v1/me/music/lyrics/{track_id}` | Synced lines when a timed `.lrc` sidecar exists, else plain lines | - |
| `POST /api/v1/me/music/import/spotify` | Import a public Spotify playlist or album into a playlist of the user | - |

Stream and cover URLs keep a configured `web_ui.path` prefix (for example `/me/musicbox/api/v1/music/...`), also
when the prefix itself contains `/me/music`. Redeeming a stream or cover URL rechecks the account, including the
effective Player API access: disabling it stops already issued URLs with 403. Playlist edits go through the
ops route documented below; there is no full-list playlist update on this API. The playlist detail answer
carries the header fields (including the edit `revision` and the catalog `view_revision`), the visible `total`, and one streamed `items`
page, in JSON or CBOR like the other list routes.

Home ranking reads the recorded play history: quick picks weight each play with a two-week half-life, listen again
follows the most recent plays album by album, forgotten favourites are starred or often played tracks idle for
60 days, and recently added follows the catalog add time. Errors answer `{ "error": "<code>" }` with 400 for bad
parameters and 404 for unknown ids and ids outside the user's target, like the rest of the music API.

### Spotify import

`POST /api/v1/me/music/import/spotify` takes a JSON body `{ "link": "...", "preview": true, "playlist_name": "..." }`
(`playlist_name` is optional). The link is a public Spotify playlist or album link (`open.spotify.com` URL or
`spotify:` URI); track, artist and other links answer 400. No Spotify account is needed and nothing is downloaded
from Spotify except the track list: the server reads the one public embed page of the link (through the configured
proxy when one is set, with a 15 second timeout and a 2 MiB size cap). Embed pages list at most 100 tracks; a
longer source answers with `truncated: true` and only the first 100 tracks are considered.

Every source track is matched against the tracks visible to the user (the user's own target catalog): the cleaned
title must match and one of the listed artists must match the track or album artist, with the duration as a
tie-breaker. Title and artist matching is fuzzy, not exact: small spelling differences still match, so a source
track listed under "Jonas Brothers" can match a catalog track by "Jonas Brother" and is then saved under the
catalog artist name. A track whose listed artists do not match fuzzily stays missing; only a source track
without usable artist names can fall back to a unique exact title within two seconds of duration. An embed
page without a track list answers `schema_changed` instead of importing an empty playlist, and `truncated`
counts the raw embed rows, so an untitled row at the cap still warns that later tracks may be missing.
Tracks outside the user's target never match. The answer carries `name`, `kind` (`playlist` or
`album`), `total`, `found`, `truncated` and `playlist_id`, plus `matched` (the catalog track DTO with its source
`index`) and `missing` (source `index`, title, artists and duration) in source order; a track matched twice stays
twice.

With `preview: true` nothing is saved and `playlist_id` stays null. Otherwise the matches become a normal playlist
of the user (an album import creates a playlist too), named `playlist_name` or the Spotify name. The playlist
stores the canonical `source_url` (`https://open.spotify.com/<kind>/<id>`), which the Web UI playlist DTO exposes
as `source_url`; Subsonic answers do not carry it. Importing the same link again replaces the entries of that
playlist and keeps its id, name and public flag. An optional `destination_playlist_id` binds a re-import save to
one playlist: the save lands only when that playlist belongs to the user and carries the submitted source,
otherwise it answers 409 `{ "error": "import_destination_mismatch" }` and stores nothing. A named destination
that is already absent answers the same mismatch before anything is fetched, so an unavailable Spotify cannot
mask it with a fetch failure. A save binds to
the destination state observed before fetching - the bound playlist id at its revision, or no playlist for
the source - and the commit compares that state again: it creates a playlist only while no playlist carries
the source and replaces entries only in the same playlist while it still carries the bound revision. A
`destination_revision` read before fetching is that bound revision (a sent revision wins over the stored
one); when a save sends no revision, the server snapshots the destination state itself before fetching. An
edit, deletion, replacement, or concurrent import landing while the import fetches and matches changes the
state, so the commit answers 409 `{ "error": "playlist_superseded" }` and stores nothing.

One import per user per 10 seconds and 20 per hour are allowed; more answers 429 with `retry_after_secs` in the
body and a `Retry-After` header. Bad links answer 400 (`invalid_link`, `invalid_id` or `unsupported_kind`), and
fetch failures answer 502 (`upstream`, `too_large` past the size cap, or `schema_changed` when the embed page no
longer matches the expected shape).

In the Web UI, the Music tab Playlists page has an "Import from Spotify" button next to the new-playlist action.
The dialog takes the pasted link and an optional playlist name (empty keeps the name from Spotify). Preview shows
how many of the source tracks were found, the matching tracks with their source position, and the missing ones
(title, artists, duration) with a button that copies the missing list to the clipboard; a truncated source says so
above the lists. "Save playlist" then performs the import and opens the new playlist. A playlist that carries a
Spotify `source_url` shows a "Re-import" action on its page instead: the dialog opens with that link prefilled
(read-only on a re-import) and without the name field, binds the save to the opened playlist, sends the
revision that page holds, and shows a reload hint when the playlist changed meanwhile. A failed reload says so
and keeps Reload available; Preview stays blocked until Reload succeeds, and a fresh preview of the reloaded
revision is required before saving again. "Update
playlist" replaces the entries of the same playlist from the current source content, keeping its id, name and
public flag. Editing the link after a preview clears the preview and disables Save until a new preview of the
edited link succeeds; Save sends the previewed link. A rate-limit answer keeps Preview and Save disabled behind a
countdown until the wait is over.

### Web UI pages

The Music tab of the user view browses the same catalog over this JSON API. A left sub-navigation (a horizontally
scrollable chip row on narrow screens) switches between Home, Search, Albums, Artists, Songs, Genres and
Playlists; album, artist, genre and playlist detail pages open inside the tab with a back button and breadcrumbs.

* **Home** shows the shelves of `GET /me/music/home`: quick picks and forgotten favourites as horizontally paged
  song grids (covers at size 128, click to play), listen again and recently added as large album cards (cover
  300, hover play button), and the top genres as chips into their genre pages. Without music the page explains
  that a music library is needed; without play history it explains that the shelves fill in after the first plays.
* **Albums** is a responsive grid of album cards (cover 300, lazy loaded) with a sort select (name, artist, year,
  recent, frequent, random). The random sort keeps one shuffle across pages: the first random page answers with
  a `seed`, and every following page sends it back as `seed=` until the sort changes.
  **Artists** is a name-sorted grid of round artist cards; the cover comes from the first album. Both load the
  next hundred entries as you scroll.
* **Songs** is the shared paged track table (action menu, number, title with small cover, artist, album,
  duration, plays, star). A double-click plays the clicked song and queues the songs that follow it in the
  current sort order, fetched across pages up to 500 songs; the title and artist sorts run on the server.
* **Genres** lists genre cards with song and album counts. A genre page shows its albums and its songs.
* **Playlists** lists your own playlists and the public playlists of other users, loading in pages as you
  scroll, with new-playlist and import-from-Spotify actions (see Spotify import above). A playlist page shows a cover mosaic of the first
  four covers, the owner, track count and duration, Play and Shuffle, and the track table. The owner can rename
  the playlist, toggle its public flag, delete it (with a confirmation), remove tracks from the row menu, and
  re-import a playlist that carries a Spotify source link. Tracks load in pages; a page whose playlist revision
  or catalog `view_revision` differs from the loaded rows restarts paging from offset zero instead of appending,
  and a successful track removal applies the ops header locally without reloading the loaded pages. A rename
  or visibility change whose answer carries a newer catalog `view_revision` reloads the loaded tracks instead,
  so a later removal never binds to rows of a view they were not read against.

Every track row and tile has the same action menu: Play, Play next, Add to queue, Add to playlist (your
playlists or a new one), Star or Unstar, Go to album and Go to artist. Album and artist cards carry the matching
subset (play, shuffle where it applies, star, and the jump to the artist). Star toggles apply optimistically and
roll back with a toast when the server write fails. The star column, the row menu, the cards and the detail
heroes of one page share one star state: a write started in one place blocks the others until it settles, a
confirmed star shows as Unstar everywhere, and fresh page data replaces a confirmed value another client has
since changed. Album pages add Play, Shuffle and Star over the whole album
with tracks grouped by disc on multi-disc albums, and its tracks load in pages as you scroll; artist pages
add Play and Shuffle (top tracks from your play counts first, then the remaining tracks of the artist's albums)
above the albums grid, and both lists load
in pages as you scroll. Search debounces input by 250 ms, drops stale answers, shows
Songs, Albums and Artists sections, and plays the first song hit on Enter. Covers are lazy loaded in fixed square
boxes at sizes 128 (rows and tiles), 300 (cards) and 600 (detail heroes), so grids do not shift while loading.

#### Now playing, lyrics and queue

Clicking the cover in the player bar, or its expand button, opens the now playing view: a full-height drawer at
the inline end of the screen with the large cover (size 600), the title, artist and album links, seek and
transport controls, volume and the star. Escape or the close button leaves it, focus stays inside while it is
open and returns to the opener afterwards. The drawer and the album and artist heroes take an accent color
averaged from the current cover in the browser; it is mixed into theme colors with `color-mix()`, its lightness
is clamped for the dark or light theme, and the theme accent shows when sampling fails.

The view has four tabs. **Now playing** shows the cover and controls. **Lyrics** reads `GET /me/music/lyrics/{id}`:
synced lines from a timed `.lrc` sidecar highlight at the engine position (with the sidecar offset applied) and
scroll to the center unless you scrolled within the last four seconds; clicking a synced line seeks there, and
plain lines show as text. **Up next** is the play queue: click a row to play it, drag rows to reorder, remove a
row, or clear everything after the current track; focus a row and press Alt+ArrowUp or Alt+ArrowDown to move it
by keyboard. The player bar queue panel is the same list. Scrolling the list loads the next page of the queue
and keeps browsed rows loaded beside the playback window around the current track; the browse range slides
with the viewport (three pages) instead of widening without bound, and the list renders only the rows under
the viewport plus a small overscan. When the loaded window slides, the row at the top of the viewport stays
in place instead of the list jumping forward. Clear Upcoming is enabled
whenever tracks follow the current one on the server, and a drag to the first loaded row does nothing while
unloaded entries sit before it. **Info** lists format, bitrate, duration, year, genre
and play count. The browser back button leaves detail pages: opening one pushes a history entry stamped with its
stack, and Back and Forward restore the entry they land on. Web playback is shared like any Subsonic client: while a
track plays in the Web player, signed-in music users whose target carries the track can see the listener's username,
the track, and the approximate start time in `getNowPlaying`, even when no scrobbling provider is enabled. The Web
player reports under the fixed client name `tuliprox-web`, and its row is keyed by report origin, so it never
replaces the row of a REST client that reports without a client name or under the same name.

| Key | Action |
| :--- | :--- |
| `Space` | Play or pause |
| `Shift+ArrowRight` / `Shift+ArrowLeft` | Next or previous track |
| `ArrowRight` / `ArrowLeft` | Seek five seconds forward or back (repeated presses add up) |
| `M` | Mute or unmute |
| `Alt+ArrowUp` / `Alt+ArrowDown` on a focused queue row | Move the row up or down |
| `Escape` in the now playing view | Close the view |

### Media URLs and playback

Browsers cannot send the API user JWT to `<audio>` and `<img>` elements, so playback and covers use bound tokens
in the `token` query parameter instead. A token binds the user music key (`music:<music_id>`), one scope
(stream or cover) and one track or cover id. Media URLs also carry `s`, a public subject handle of the token
subject: the first 32 hex chars of the blake3 hash of the music key. It reveals neither the username nor the
music id, and it lets the media routes resolve the account in one lookup and verify the token once, instead of
trying the token against every account. A missing, malformed or unknown `s` answers 401. Because the subject is
the music key and not the username, a deleted and recreated account with the same name but a new `music_id` gets
a new handle and cannot reuse URLs minted for the old account. Token values in URLs are masked in log lines like
every other query value.

`GET /api/v1/me/music/tracks/{id}/stream-url` (JWT) answers `{ "url": ..., "expires_in": ... }` for one visible
track. The stream token lives for the track duration plus 1800 seconds, clamped to between 3600 and 14400 seconds;
`expires_in` reports that lifetime in seconds. The optional `format` and `max_bitrate` query parameters pass
through into the returned URL. When a stream answers 401 or 403, mint a fresh URL and restore the position; the
server allows no grace period past expiry.

`GET /api/v1/music/stream/{id}` needs no JWT, only `s` and the token. It accepts `s`, `token`, `format`,
`max_bitrate` and `time_offset` (seconds) and then serves exactly like the Subsonic `stream` endpoint: Range
requests answer 206,
other formats and lower bit rates transcode through ffmpeg (with `time_offset` seeking), and the normal connection
accounting of the user applies. Transcoding follows the `subsonic.transcoding` switch when a Subsonic block
exists; without one it stays on, and ffmpeg availability still applies.

`GET /api/v1/music/cover/{id}` likewise needs only `s` and a cover token and accepts `s` and `size` (128, 300
or 600 in the Web UI; the handler clamps sizes like `getCoverArt`). Cover tokens use 15-minute buckets: every mint inside one bucket
yields the same token, and a token stays valid through the bucket after its mint bucket, so URLs remain cacheable
while changing `size` keeps the same token valid. The `cover_url` values in the DTOs already carry such a token at
size 300; replace the `size` parameter for other sizes instead of re-reading the catalog.

Both media routes recheck the token owner on every request: the account must still exist, pass the same status,
expiry and network access checks as a Subsonic stream, still hold the music key in the token, and the track or
cover must still be visible in the user's target. Error mapping: a missing, malformed or unknown `s`, or a
missing, wrong-scope, wrong-resource or expired token answers 401; a valid token whose user or track is no
longer allowed answers 403; an unknown track or cover id answers 404. Success answers carry
`Referrer-Policy: no-referrer` and `Cache-Control: private` (covers: `private, max-age=900`), so token URLs
never leak as referrers and never enter shared caches. The JSON answers of the `/me/music` and `/admin/music`
APIs carry `Cache-Control: private, no-store` for the same reason: they mint bound stream, cover and radio URLs.

### Write actions

The write routes run behind the JWT and commit through the same per-user state path (with the same incarnation
fences) as the Subsonic handlers, so both APIs always show the same stars, ratings, playlists and queue:

| Route | Body and answer |
| :--- | :--- |
| `PUT /api/v1/me/music/star/{kind}/{id}` | `kind` is `track`, `album` or `artist`; answers `{ "id", "kind", "starred": true }` |
| `DELETE /api/v1/me/music/star/{kind}/{id}` | Same kinds; answers `starred: false` |
| `PUT /api/v1/me/music/rating/{id}` | `{ "rating": 0..5 }` (0 clears); answers the stored rating |
| `POST /api/v1/me/music/playlists` | `{ "name", "track_ids"?, "source"? }`; answers 201 with the playlist header only (its tracks load through the detail page). A `source` expands in this one request, so a failed expansion leaves no playlist behind |
| `POST /api/v1/me/music/playlists/{id}/ops` | `{ "revision"?, "view_revision"?, "ops": [...] }`; atomic playlist edits bound to the read revision, positional edits also to the read `view_revision`, see below. Answers the playlist header only; owner only |
| `DELETE /api/v1/me/music/playlists/{id}` | Answers 204; owner only |
| `GET /api/v1/me/music/queue` | One page `{ "revision", "total", "current_entry_id"?, "current_index"?, "position_ms", "position_version", "offset", "limit", "entries": [{ "entry_id", "track" }] }`; `offset` and `limit` (default 100, maximum 500) page the visible entries, `around=current` returns the page holding the current entry; CBOR on `Accept: application/cbor` |
| `PUT /api/v1/me/music/queue/position` | `{ "revision", "entry_id", "position_ms", "position_version" }`; answers the same fields back with the bumped `position_version`. A stale revision or an unknown entry answers `409 { "error": "queue_superseded", "position_version" }`, a stale position version answers `409 { "error": "position_superseded", "position_version" }`; both conflict bodies carry the stored `position_version` so the caller can adopt it |
| `POST /api/v1/me/music/queue/ops` | `{ "revision"?, "position_version"?, "ops": [...] }`; atomic edits, see below. Batches writing the current entry or position must send the current `position_version`. Answers `{ "revision", "position_version", "created_entry_ids" }` |
| `POST /api/v1/me/music/now-playing/{id}` | `{ "time_ms"?, "playback_id"? }`; notes now playing without counting a play and answers `{ "playback_id" }`: the submitted attempt of this play start, minted by the server when none was sent. The server also mints an id when the submitted one is empty (after trimming) or longer than 128 characters: a minted id is a fresh random id that never repeats after a restart, and refreshing an attempt keeps its existing id. Always scrobble with the returned `playback_id`: an overlong submitted id counts as unnamed, so its scrobble report can still count on the live now-playing evidence of the same track, but it finds no registered attempt of its own. When the per-user report budget (60 reports per minute) is exhausted, this route answers 200 `{}` and registers no attempt, so the client holds no `playback_id` for that play start and must handle the empty answer before submitting a scrobble |
| `POST /api/v1/me/music/playback/refresh` | `{ "playback_id", "track_id" }`; renews the evidence of one named playback attempt for a retained retry and answers `{ "playback_id" }`. It never publishes now playing and never touches the now-playing row or the scrobbler forward, so refreshing an older play cannot replace the track that is playing now. Answers 200 `{}` when the per-minute budget is spent, when no usable id was sent, or when the id is still live-bound to another track; an expired attempt registers fresh for its track. A live playback id stays bound to its track: naming it for another track on any registration route is rejected, so the client mints a new id for a new play start |
| `POST /api/v1/me/music/scrobble/{id}` | `{ "time_ms"?, "playback_id"? }`; counts the play, records the history (with the playback id) and forwards to external scrobblers. A submission counts only with live evidence of the same user for the track (inside its duration plus one minute of slack), bound to the named playback attempt when one is sent, so two tabs keep separate evidence; at most 60 Web play reports per user per minute are admitted. A recorded play answers `{ "recorded": true }`; a submission that stored nothing answers `{ "recorded": false }` - it does not prove the play was dropped everywhere, because a concurrent submission naming the same playback id may still be recording it. Resubmitting with the same `playback_id` after a recorded play answers `{ "recorded": true }` again without counting or forwarding a second time, for as long as the play sits in the user's recorded history, including after the live evidence expired, was evicted, or the server restarted, so a retry after a lost response is safe inside that window. The track must stay visible for that answer: if the track later leaves the user's target, the history keeps the play but the retry skips the receipt lookup and answers not found instead of `recorded: true`. Provider forwarding is best-effort: a provider send still pending when the server stops is lost with its in-memory job, and repeating the same playback id after a restart answers `recorded: true` without re-forwarding it. The history window counts by playback time, not by submission order: it keeps the 1500 counted plays with the newest `time_ms`, so a submission carrying an older timestamp can leave the window at once, and a retry after its evidence expires can count again. Only a play recorded through this Web route answers this way - the same id reported over Subsonic REST never satisfies the Web receipt, even for the same account and track. The acknowledgement precedes the scheduled disk flush: if the process stops before that flush lands, the history record is lost even when an external scrobbler already received the play, and refreshing the attempt and retrying after the restart can count and forward it again. A retry after the play left the history can likewise count again |

The queue is shared with the Subsonic play queue, so other clients resume the same queue. Every entry carries
a stable per-user entry id and an order key; only the entries an edit names change on disk. The player tracks the
queue `revision`, which grows on every content change (queue edits and Subsonic saves) and never on a position
write. The queue also carries a `position_version` that grows on every accepted position write and on every
Subsonic play-queue save (`savePlayQueue`/`savePlayQueueByIndex`), because that save replaces the current entry
and position too; queue pages and ops answers return its current value. A position write lands only while its `revision`
and `position_version` still match and its entry still exists, so a delayed older seek inside one revision
answers `409 { "error": "position_superseded", "position_version" }` and stores nothing, while a stale revision or unknown entry
answers `409 { "error": "queue_superseded", "position_version" }`; both conflict bodies carry the stored
`position_version`. Adopting that version alone recovers only a position conflict inside the same revision: a
caller whose own acknowledgement a restart lost adopts the server value and retries instead of failing every
later write. When the revision changed, the server checks it before the position version and answers
`queue_superseded` again to a retry that only adopted the version, so the caller reloads the queue page,
takes the current revision, and checks that its entry still exists before retrying. Existence alone is not
enough: compare the reloaded page's current entry with the entry the position write meant, and retry the old
position only when that entry is still the intended current entry - otherwise the retry makes the old entry
current again behind the client that selected the new one. The ops batch binds the
same way whenever it writes the current entry or the position (`set_current`, `play`, `play_source`, `clear`, or an edit removing the current entry):
it must send the current `position_version`, a missing or stale one answers `409 { "error": "position_superseded" }`
with nothing stored, and an accepted batch grows the version it returns. Content-only batches need no
`position_version` and leave it unchanged.

Queue edits go through `POST /api/v1/me/music/queue/ops` as one atomic batch: either every edit applies or none
does. The edits are `append` (`track_ids`), `insert_after` (`entry_id` or `null` for the front, `track_ids`),
`remove` (`entry_ids`), `move` (`entry_id`, `after` or `null` for the front), `clear`, `play` (`track_ids`,
`start_index`), `append_source` and `play_source` (see below), `set_current` (`entry_id`, `position_ms`),
`remove_after` (`entry_id`; drops every entry after it, hidden entries included) and `shuffle_after`
(`entry_id` or `null` for the whole queue, `seed`; shuffles the entries after it server side, hidden entries
included), each tagged with its `"op"` name. A batch may omit
`"revision"`; when it is given it must still match, which the player uses for moves and current changes from a
stale window. An unknown entry id answers `409 { "error": "queue_superseded" }`, a track id outside the user's
target answers 404, and a batch whose result would pass the 5000-entry limit answers
`400 { "error": "limit" }` with no change. A batch carries at most 64 edits, and its source expansions
retain at most 10000 track ids in total (identical sources share one expansion, a shuffled clone counts
again); past either bound the batch answers `400 { "error": "limit" }` before anything applies. The
answer carries the new revision, the current `position_version`, and the entry ids the batch created,
never the whole queue.

`append_source` and `play_source` carry one source instead of a track list:
`{ "source": "playlist" | "album" | "artist" | "genre", "id": ..., "start_index"?: ..., "shuffle_seed"?: ... }`
(the genre name for a genre). The server expands the visible tracks of the source, so the browser sends no
track list for a whole playlist, album, artist or genre play. A playlist source names an own playlist or
another user's public playlist; an album source keeps album order; an artist source keeps the top-tracks
ranking (most played first) and then appends the remaining visible tracks of the artist's albums in album
order, without duplicates; a genre source keeps title order. `play_source`
caps the expansion at 5000 tracks, then shuffles it with `shuffle_seed` when given, and `start_index` counts
the capped list (default 0) and becomes the current entry; an index at or past the capped list answers
`400 { "error": "invalid_start_index" }`. `append_source` shuffles the same way when a seed is given and
stops at the room the working queue leaves under the 5000-entry limit when the batch applies, so earlier
removals in the same batch free room and earlier appends consume it. An unknown or invisible
source, or one without visible tracks, answers 404 and stores nothing; an out-of-range `start_index`
answers `400 { "error": "invalid_start_index" }`. The Web UI plays and shuffles the album, artist, genre and
playlist heroes through these source edits and refetches only the queue page around the new current entry.

Playlist edits go through `POST /api/v1/me/music/playlists/{id}/ops` as one atomic batch of small operations,
each tagged with its `"op"` name: `rename` (`name`), `set_public` (`public`), `set_comment` (`comment` or
`null` to clear), `append` (`track_ids` in order), `append_source` (`source`, a playlist, album, artist or
genre descriptor without start or shuffle fields; the server appends its visible tracks), `remove_at`
(`positions`) and `move` (`from`, `to`). `remove_at` positions and the `move` endpoints count the visible
entries only: the server maps each visible position to its stored entry, so hidden entries stay stored in
place through removals and moves. Every playlist carries an edit `revision` that grows on every successful
edit (this route, Subsonic playlist writes and re-imports alike); a batch may send the `revision` it read,
and a mismatch answers `409 { "error": "playlist_superseded" }` with nothing applied, so a stale tab reloads
instead of removing the wrong track. Positional edits (`remove_at`, `move`) also bind the catalog
`view_revision` every playlist header carries: a catalog change shifts visible positions without changing
the playlist revision, so sending a stale `view_revision` answers the same 409 with nothing applied. The
server checks `view_revision` only when the client sends it, so clients must send both the read `revision`
and the read `view_revision` on every positional batch: omitting `view_revision` leaves the positions
unprotected, and a catalog change that hides an earlier track then lets `remove_at` position 0 remove the
next visible track instead.
Duplicate occurrences of one track stay independently editable by
position while the revision matches. An `append_source` whose visible tracks would pass the 5000-entry
limit answers `400 { "error": "limit" }` instead of truncating. A position outside the visible entries answers
`400 { "error": "invalid_position" }`, a track id outside the user's target answers 404, and a batch whose
result would pass the 5000-entry limit (or the 256-character name or 1024-character comment limit) answers
400 with no change: a rejected batch keeps the old name, public flag, comment and entries. The answer carries
the playlist header only (`id`, `name`, `comment`, `owner`, `public`, `song_count`, `duration_secs`,
`created_ms`, `changed_ms`, `cover_url`, `source_url`, `revision`, `view_revision`), never the track list; the Web UI applies the header
locally and keeps its loaded page. The Subsonic `updatePlaylist` route keeps its protocol replace semantics
for external clients.

Hidden entries (tracks the user's target cannot currently see) stay stored. Reads skip them server side:
`total`, `current_index` and the page count visible entries only, and a hidden current entry answers no current
id, no index and position zero. Edits never touch entries they do not name, so append, insert, remove and move
leave hidden entries in place; `clear`, `play`, `remove_after` and `shuffle_after` act on the named tail as a
whole, hidden entries included. The
Subsonic `savePlayQueue` routes keep their explicit full-replace semantics for external clients; a replace
assigns fresh entry ids and bumps the revision.

Only the playlist owner may change a playlist; another user answers 403 and an unknown playlist 404. Ids outside
the user's target answer 404 on the write routes and store nothing, like on `/rest`.

### Editing track metadata (admin)

Web users with the `library.write` permission can correct track metadata in the admin music view of the playlist
explorer (track row menu *Edit*, or select tracks and use the bulk bar). Reading the edit state needs
`library.read`; there is no separate metadata permission, and proxy (API) users and Subsonic credentials never
write. Edits are stored as overrides inside Tuliprox (`music_overrides.json` below the metadata storage, written
atomically and owner-only); the audio files are never modified. A rescan keeps the overrides. Precedence is
override over tag over derived file name. Overrides apply when the music index is built, before target filters
run, so a filter such as `Genre = "Jazz"` and radio station filters already see the edited values. Saving an
edit triggers an index rebuild at once; if that rebuild fails, it retries until the edit is published. One
exception: when the edited track's catalog row is unreadable, the rebuild skips the track and completes without
retrying, so the track stays absent from the published index although the edit is stored; another rebuild after
the row reads again is the recovery step. A rebuild or target run that cannot read the override store itself
fails instead of publishing values without the edits. The
per-target music sets refresh at their next run, so run the targets after bulk corrections that should change
target membership.

| Route | Permission | Body and answer |
| :--- | :--- | :--- |
| `GET /api/v1/music/admin/tracks/{id}/metadata` | `library.read` | Effective values with the source of every field (`override`, `tag` or `derived`; covers name their layer) |
| `PUT /api/v1/music/admin/tracks/{id}/metadata` | `library.write` | Field edits: absent leaves a field untouched, explicit `null` clears its override, a value sets it |
| `POST /api/v1/music/admin/tracks/metadata/bulk` | `library.write` | `{ "ids", "set", "clear", "renumber_by_filename"? }` applied atomically (at most 5000 ids); answers `{ "updated" }` |
| `PUT /api/v1/music/admin/tracks/{id}/cover` | `library.write` | Multipart custom cover for one track (JPEG or PNG, at most 5 MiB) |
| `PUT /api/v1/music/admin/tracks/cover` | `library.write` | Multipart cover plus one `id` field per track |
| `DELETE /api/v1/music/admin/tracks/{id}/cover` | `library.write` | Removes the custom cover of one track |
| `DELETE /api/v1/music/admin/tracks/cover?id=..&id=..` | `library.write` | Removes the custom covers of many tracks |

Editable fields are `title`, `artist`, `album_artist`, `album`, `genres` (a list), `year` (1000 to 9999), `track`
and `disc` (over 0). Validation answers carry the exact error code in the `error` field, for example
`invalid_year`, `invalid_track`, `field_too_long` or `unknown_track_id`; a bulk batch with an invalid id applies
nothing. Bulk set fields apply to every selected track; `clear` names fields whose overrides are removed.
`renumber_by_filename: true` numbers the batch from 1 in file name order. A cover upload past the 6 MiB request
limit answers `413` with `cover_too_large`, and a form whose id fields list more than 5000 ids answers `400`
with `too_many_ids`. A custom cover wins over embedded,
folder and Deezer artwork everywhere it is served. When a track file is removed, its override is kept for
30 days and then pruned on the next index rebuild whose catalog read completely - any complete rebuild can
prune it, including one triggered by an unrelated metadata edit, so postponing scans does not retain the
override. An unreadable catalog row starts no missing timer, and a file that still exists on disk keeps its
override even while its scan directory is out of the catalog. The same applies to a file behind a directory
that cannot be searched: an inaccessible file is never stamped missing or pruned. Pruning itself can still
fail after a complete catalog read - for example when the updated override file cannot be written. The
failure is logged, the override stays, and a later rebuild retries the pruning.

## Web UI music tab and player

A signed-in API user who may browse music (the `music` player feature is on and `capabilities.music` answers
`true`) sees a **Playlist | Music** tab switch in the API user view. Users without the capability see the playlist
view unchanged. The music player engine sits above the tab switch, so playback continues while the user moves
between the tabs, and the player bar stays pinned to the bottom of the view. Leaving the signed-in view
(signing out or switching users) tears the player down instead: both audio elements stop, timers and listeners
drop, pending writes go inert, and the media session clears, so no track keeps playing under the next account.

The Music tab holds the home shelves, the browse pages, search and the now playing view described under
"Web UI pages" above.

The bottom player bar shows the cover, title and artist, previous and next buttons, play and pause, a shuffle
toggle, a seek slider with elapsed and total time, a star toggle for the current track, a volume slider with a
mute button, and a queue toggle that opens the queue list. Queue entries start their track on click and can be
reordered by drag and drop or with Alt + Up / Alt + Down. On narrow screens the bar collapses to the cover, title, play and
pause, and next. Every control carries a translated label, and the sliders announce their position.

Playback uses two audio elements (current and preloaded next). The next track starts loading at 12 seconds
remaining. When the browser cannot play a track format, the player requests the mp3 stream instead and seeks
with `time_offset`; regular playback seeks with `currentTime`. A media error mints a fresh stream URL once
and resumes at the previous position, which covers expired bound tokens. The Media Session API supplies lock
screen and hardware key controls (play, pause, previous, next, seek). Volume is kept in the browser local
storage. The player keeps only a window of queue entries around the current track (one 100-entry page on either
side), loads more pages when the queue panel scrolls, and sends edits as queue operations. Seeks, track changes
and a periodic save while playing send position-only updates two seconds after the last change. It restores
paused at the saved position on the next visit from the page around the current entry, so other Subsonic clients
resume the same queue. When a write answers `queue_superseded`, the player refetches that page instead of
overwriting the newer queue. A queue page older than the acknowledged position version earns one fresh read;
when it is still older, the player recovers to the server page instead of re-reading the same page. A pending
position save revalidates the current entry and its track before sending, and a source recovery that leaves an
empty queue stops playback and clears the player state instead of letting the lost track keep sounding.
Dragging the seek slider
only moves the displayed position; the seek follows on release, so transcoded playback reloads once per drag
instead of once per step. Starting a track posts now-playing with a fresh playback id, and a play scrobbles
once through the same id after half of the track (at most four minutes); resuming after a pause publishes
now playing for the current playback again, and an unconfirmed resume refreshes that attempt silently before
the scrobble, so a long pause does not lose the count as long as the refresh and the submission succeed.
Recovery depends on both: when the per-minute report budget is exhausted after a long pause, the refresh
answers empty and its attempts can use up the submission retries before the budget resets, so the player
stops retrying without recording the play.
Only actually heard playback counts toward that scrobble, so seeking near the end of a track does not submit one. On a
transcoded stream the position display adds the seek offset to the stream time and keeps the track duration, so seeks
show the position inside the track. Queue edits stop at the server limit of 5000 entries and say so instead of asking
the server to reject the whole save; the player bar then shows a notice and keeps the existing queue.

Keyboard shortcuts apply while the focus is not in a text input, textarea, select or slider:

| Key | Action |
| :--- | :--- |
| Space | Play or pause |
| Shift + Left / Shift + Right | Previous or next track |
| Left / Right | Seek five seconds back or forward; presses within 400 ms add up into one seek |
| M | Mute or unmute |

## Scrobbling

A scrobble submission also records the play count and, when forwarding is enabled, hands the play to a background
worker for the external services. The request itself never waits on the network; when a service is slow or down, the
local scrobble still succeeds.

Enable each service under `subsonic.scrobbling` in `config.yml`:

| Field                             | Type   | Default                        | Meaning                                                                                 |
|:----------------------------------|:-------|:-------------------------------|:----------------------------------------------------------------------------------------|
| `scrobbling.listenbrainz.enabled` | Bool   | `false`                        | Forward submissions to ListenBrainz.                                                    |
| `scrobbling.listenbrainz.api_url` | String | `https://api.listenbrainz.org` | Base URL of the ListenBrainz API.                                                       |
| `scrobbling.lastfm.enabled`       | Bool   | `false`                        | Forward submissions to Last.fm.                                                         |
| `scrobbling.lastfm.api_key`       | String | unset                          | Your Last.fm API key. Keep it in the environment and reference it with `${env:...}`.    |
| `scrobbling.lastfm.api_secret`    | String | unset                          | Your Last.fm API secret. Keep it in the environment and reference it with `${env:...}`. |

The config API never returns a literal Last.fm key or secret: the Web UI shows a mask instead, and saving the
mask back keeps the stored value. An `${env:...}` reference stays visible as written and can be saved through
the Web UI or `POST /api/v1/config/main` unchanged.

Per user, in the Web UI user list under "Music scrobbling":

* ListenBrainz: paste the user's token and save. The token is validated against the service before it is stored;
  an empty value clears it.
* Last.fm: "Connect" fetches a token and opens the Last.fm authorization page in a new tab. Approving there
  redirects to Tuliprox's callback, which stores the session. Returning and pressing "Refresh" reloads the
  updated status in the dialog. The pending authorization stays valid for 10 minutes. "Disconnect" deletes
  the stored session.

The same settings are available over the admin API (with web authentication on, reads need `user.read` and changes
need `user.write`; with web authentication off there is no layer):

| Route                                                              | Purpose                                        |
|:-------------------------------------------------------------------|:-----------------------------------------------|
| `GET /api/v1/subsonic/users/{username}/scrobbling`                 | Status: configured/connected flags only.       |
| `PUT /api/v1/subsonic/users/{username}/scrobbling/listenbrainz`    | Validate and store, or clear, the LB token.    |
| `POST /api/v1/subsonic/users/{username}/scrobbling/lastfm/connect` | Start the Last.fm connect flow (auth URL).     |
| `DELETE /api/v1/subsonic/users/{username}/scrobbling/lastfm`       | Disconnect Last.fm for the user.               |
| `GET /api/v1/subsonic/lastfm/callback`                             | Last.fm redirect target; needs no admin token. |

Privacy: status answers say only whether a ListenBrainz token is configured, whether Last.fm is connected (plus the
Last.fm username), and whether each service is enabled in the server config. The token and the Last.fm session key
are never returned by any API and never written to the log; they exist only in the per-user state file described
above. A disconnect and a token change answer only after the change is flushed to that file; when the flush
fails they answer an error instead, but what stayed active in memory depends on the change. A failed clear or
disconnect leaves the provider off in this process: the in-memory state is already cleared or disconnected, and
it stays off unless a credential is installed again.
Retrying the request runs a new clear: it also removes a credential that was installed after the failed one,
and a credential change that lands between that clear and its flush can still supersede it.
A failed replacement of a ListenBrainz token keeps the new token active in memory instead: the token passed
validation and stays stored in this process, so new scrobbles
can forward to it while ListenBrainz forwarding is enabled, and the error is no confirmation that forwarding
stopped. When the account is removed and re-added under the same music id between the change and the flush, the
answer is HTTP 409 instead: the flush of the successor entry is never acknowledged as the changed entry, the
client can retry the request, and the change reaches disk only through a flush of the account that committed it.

Retries: each service queue holds 1000 jobs and drops further scrobbles for that service when full. Each
submission is sent with a 10-second timeout and up to 5 attempts in total, with exponential backoff (capped at
60 seconds per step) that honors a server `Retry-After`. Now-playing notes are sent once, without retry.
Last.fm skips tracks of 30 seconds or shorter, and an invalid-session answer clears the stored Last.fm
session instead of retrying. Plays only queue for a service that is enabled and connected for the user. A queued
job captures the connection it was queued for: replacing the token or session, or disconnecting, before the send
or a retry drops the job instead of sending it under the new credential.

## Artist images

For artists that still have no image, the server can look one up at TheAudioDB and fanart.tv. Custom covers and
Deezer images stay in front; a found image only fills an artist without any cover. There is no extra switch: a
source is used when its key is set, and the stored images are used only while at least one key is set.

| Field                              | Type     | Default   | Meaning                                                                                        |
| :-------------------------------   | :------- | :-------- | :--------------------------------------------------------------------------------------------- |
| `artist_images.theaudiodb_api_key` | String   | unset     | Your TheAudioDB API key. Keep it in the environment and reference it with `${env:...}`.        |
| `artist_images.fanart_api_key`     | String   | unset     | Your fanart.tv API key. Keep it in the environment and reference it with `${env:...}`.         |
| `artist_images.cache_days`         | Int      | `30`      | Days a miss stays stored before it is asked again. Must be at least 1.                         |

A key that you add later is used for artists without a stored miss, and for the others after `cache_days`.

TheAudioDB is asked first, then fanart.tv, until one image is found. What leaves the server is only the artist
name, or the artist's MusicBrainz id when the artist has one; fanart.tv is asked by MusicBrainz id only. The
keys are never logged and never returned by the config API: the Web UI shows a mask instead, and saving the mask
back keeps the stored value. An `${env:...}` reference stays visible as written.

## Limitations

* Music folders are the library scan directories, named by their directory `name`. Remote media-server
  catalogs (Jellyfin, Emby, Plex) are not
  exposed over `/rest`.
* Music tracks reach M3U, Xtream or STRM outputs only through a `music_library` input attached to a target. The
  `library` input carries the movie and series library only.
* Per-user state for tracks outside the user's target (stars, ratings, playlists, play queue, bookmarks, play counts)
  stays stored but hidden. It is not deleted and reappears when the target carries the tracks again.
* There is no metadata enrichment: no MusicBrainz, Cover Art Archive or Last.fm lookups for artist and album info,
  similar songs or top songs (see the empty-data endpoints above), and no internet lookups during requests.
* No jukebox, podcasts, internet radio, shares, user administration, chat or video endpoints (HTTP 501 and 410
  above).
* `startScan` does not start a scan. Run library scans through the library features (schedules, CLI, library API).
* Tag probing, cover extraction, cover scaling and transcoding need `ffmpeg`/`ffprobe` on the host. Without
  ffmpeg, streams stay raw and no embedded covers are extracted.

## Client setup tips

* Server URL: the Tuliprox base URL (scheme, host and port). The client appends `/rest` itself.
* Username: the api-proxy username. Password: the user's music password when one is set, otherwise the normal user
  password. Token authentication is computed by the client from that password; no extra setup is needed.
* If the client offers an `apiKey` field, put the music password there and send it on its own (the server finds the
  user from the key). Do not combine it with a username or password field; that answers error 43.
* Enable a client's "legacy authentication" (plain `p=`) setting only when the client has no token support, and
  only together with `subsonic.legacy_plaintext_auth: true` on the server. Prefer token auth everywhere else.
* Serve Tuliprox over HTTPS when clients connect from untrusted networks (see
  [Reverse Proxy](./reverse-proxy.md)).
