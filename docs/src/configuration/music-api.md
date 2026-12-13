# Music API (Subsonic / OpenSubsonic)

Tuliprox serves a Subsonic/OpenSubsonic-compatible music API under `/rest/*` over the audio files in your local
library. Music clients such as Symfonium, Feishin, Tempo, Amperfy, DSub, Ultrasonic and Substreamer can browse the
catalog, stream and download tracks, read cover art and lyrics, and keep per-user playlists, stars, ratings and play
queues. The API is off until you enable it.

The server URL in the client is the Tuliprox base URL (for example `http://tuliprox-host:8901`). The API itself lives
at `/rest`; every endpoint answers both `/rest/<name>` and `/rest/<name>.view`, on GET and on POST with a
form-urlencoded body. Responses use the Subsonic envelope (`status`, `version`, `type`, `serverVersion`,
`openSubsonic`) in XML by default, JSON with `f=json`, or JSONP with `f=jsonp` and a `callback` parameter.

## Setup

Three parts are needed: a library scan directory for the music files, the `subsonic:` block in `config.yml`, and a
user who may use the API.

### 1. Library scan directory

Add a scan directory with `content_type: music` under `library:` in `config.yml` (see
[Local Media Library](./local-library.md)). Directories with `content_type: auto` (the default) also catalog audio
files: `auto` classifies by file extension. Each scan directory keeps its own `enabled`, `recursive` and
`follow_symlinks` settings.

The default `supported_extensions` list contains the video extensions and these audio extensions: `mp3`, `flac`,
`m4a`, `aac`, `ogg`, `oga`, `opus`, `wav`, `wma`, `aiff`, `ape`, `wv`. Extension matching ignores case and a
leading dot.

Music files are recognized by the built-in audio extension list: `mp3`, `flac`, `m4a`, `aac`, `ogg`, `oga`,
`opus`, `wav`, `wma`, `aiff`, `ape`, `wv`. Only files with one of these extensions become music tracks. Adding
other extensions to `supported_extensions` does not make them tracks: a music directory catalogs only the
built-in audio extensions, and an `auto` directory classifies any other extension as video.

A custom `supported_extensions` list must include the audio extensions your library uses. A file becomes a
track only when its extension is in both the configured list and the built-in audio list, so removing an
audio extension from `supported_extensions` removes those files from the catalog.

Run a library scan after adding the directory (schedule, CLI `--scan-library`, or the library scan API). The music
catalog is built from the scan result and is rebuilt after every scan.

### 2. The `subsonic:` block

| Field                     | Type   | Default                                | Meaning                                                                                                                         |
|:--------------------------|:-------|:---------------------------------------|:--------------------------------------------------------------------------------------------------------------------------------|
| `enabled`                 | Bool   | `false`                                | Serve the music API under `/rest`. While disabled, every `/rest` request answers HTTP 404.                                      |
| `legacy_plaintext_auth`   | Bool   | `false`                                | Accept plain-text password auth (`p=`). See Authentication below.                                                               |
| `ignored_articles`        | String | `The El La Los Las Le Les Die Der Das` | Space-separated articles stripped from the front of sort names for the index letter. An empty value disables stripping.         |
| `transcoding`             | Bool   | `true`                                 | Transcode streams with ffmpeg when a client asks for another format or a lower bit rate. `false` always serves the stored file. |
| `max_transcodes`          | Int    | `4`                                    | Maximum concurrent ffmpeg transcodes. Must be at least 1.                                                                       |
| `scrobbling.listenbrainz` | Block  | `enabled: false`                       | ListenBrainz forwarding. See Scrobbling below.                                                                                  |
| `scrobbling.lastfm`       | Block  | `enabled: false`                       | Last.fm forwarding. See Scrobbling below.                                                                                       |

### 3. User access

A user may use the music API only when all of these hold:

* `subsonic.enabled` is `true`.
* The resolved player feature `music` is on for the user. Set `player_features.music: true` on the user or on the
  user's plan in `api-proxy.yml`; explicit user values override plan values. Unset on the user inherits the
  plan value; off only when neither the user nor the plan sets it.
* The account passes the normal proxy-user checks (active, not expired, plan resolvable, filter valid) and has a
  target.
* The user's `network_access` rules allow the client address (see Authentication).

Optionally set a per-user `subsonic_password` on the user (`user[].credentials[].subsonic_password` in
`api-proxy.yml`, or in the user form in the Web UI). It is trimmed, and a blank value counts as unset. Its semantics
are described under Authentication.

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

### Setup in the Web UI

Every setting above is also available in the Web UI. Config pages open read-only; switch them to edit mode with the
lock button at the top right and save when you are done.

1. **Scan directory:** Settings > Config > tab "Library". Add a scan directory and set its content type to "Music"
   (or keep "Auto"), then run a library scan as described in step 1.
2. **API settings:** Settings > Config > tab "Subsonic music API". This tab holds the `subsonic:` block: "Enabled",
   "Legacy plaintext auth", "Ignored articles", "Transcoding", "Max. transcodes", and the ListenBrainz and Last.fm
   sections for scrobbling.
3. **User access:** Settings > User, open a user with "Edit" in the row menu.
   * "Music API password" sets the optional `subsonic_password`. "Generate" creates a random password in the
     browser, "Clear" removes it. Save the user to apply it.
   * Under "Player features", set "Music" to "Enabled", or leave it on "Inherit from plan".
   * Settings > Plans has the same "Music" switch for all members of a plan.
4. **Scrobbling per user:** Settings > User, row menu > "Music scrobbling". Here you store the user's ListenBrainz
   token and connect or disconnect Last.fm (see Scrobbling). The entry is shown only while the music API is enabled
   and only to admins with write access to users.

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
  `CD 2`, `Disc 3`) belong to the album in the parent folder and give the disc number.
* Album folders may carry a year: `2001 - Album`, `Album (2001)` or `Album [2001]`.
* File names: `01 - Title`, `01 - Artist - Title` or `Artist - Title`. A leading number of 1 to 3 digits followed by
  `-` is the track number.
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
evicts the oldest files first. Responses carry an ETag and `Cache-Control: public, max-age=86400`, so unchanged
covers answer 304.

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
| `getArtistInfo`, `getArtistInfo2`     | Empty artist info (see below).                 |
| `getAlbumInfo`, `getAlbumInfo2`       | Empty album info (see below).                  |
| `getSimilarSongs`, `getSimilarSongs2` | Empty song list (see below).                   |
| `getTopSongs`                         | Empty song list (see below).                   |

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
| `getNowPlaying`                                    | What users are playing right now (in memory).             |
| `getPlayQueue`, `savePlayQueue`                    | The saved play queue.                                     |
| `getPlayQueueByIndex`, `savePlayQueueByIndex`      | Play queue by index (extension).                          |
| `getBookmarks`, `createBookmark`, `deleteBookmark` | Bookmarks on tracks.                                      |
| `getUser`                                          | The signed-in user and its folder list. Own account only. |
| `getScanStatus`                                    | Whether a scan runs, and the track count.                 |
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
`apiKeyAuthentication`, `songLyrics`, `transcodeOffset`, `indexBasedQueue`.

Endpoints answered with HTTP 501 (after sign-in, plain text, no envelope): the podcast endpoints
(`getPodcasts`, `getNewestPodcasts`, `refreshPodcasts`, `createPodcastChannel`, `deletePodcastChannel`,
`deletePodcastEpisode`, `downloadPodcastEpisode`, `getPodcastEpisode`), `jukeboxControl`, the share endpoints
(`getShares`, `createShare`, `updateShare`, `deleteShare`), the internet radio endpoints
(`getInternetRadioStations`, `createInternetRadioStation`, `updateInternetRadioStation`,
`deleteInternetRadioStation`), and the user administration endpoints (`createUser`, `updateUser`, `deleteUser`,
`changePassword`, `getUsers`, `getAvatar`).

Endpoints answered with HTTP 410 (removed from the spec, will not be implemented): `search`, `getChatMessages`,
`addChatMessage`, `getVideos`, `getVideoInfo`, `getCaptions`, `hls`.

Endpoints that return empty data until metadata enrichment exists: `getArtistInfo` and `getArtistInfo2` answer an
empty info object, `getAlbumInfo` and `getAlbumInfo2` answer an empty info object, `getSimilarSongs` and
`getSimilarSongs2` answer an empty song list, and `getTopSongs` always answers an empty song list (it needs a
`artist` or `id` parameter). Unknown artist, album or song ids answer error 70 as usual.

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

## Per-user data

Playlists, stars, ratings, play counts, the play queue and bookmarks are stored per user in one JSON file each:
`<storage_dir>/subsonic/users/<hash>.json`, where `<hash>` is the hex BLAKE3 hash of the username. The state is kept
in memory while the server runs and written back through atomic file writes, debounced about 2 seconds behind the
last change and flushed on shutdown. Because the file also holds the scrobbling credentials, treat `storage_dir` as
confidential.

Limits per user: 1000 playlists with at most 10000 entries each (names up to 256 characters, comments up to 1024),
a play queue of at most 5000 entries, and at most 1000 bookmarks. Ratings run from 0 to 5; 0 clears the rating. A
playlist with `public: true` is visible to other music users in `getPlaylists` and `getPlaylist`. Play counts grow
only on a scrobble submission (`submission=true`, the default); `submission=false` only sets the now-playing entry.

The now-playing list behind `getNowPlaying` is in memory only and is empty after a restart.

A state file with invalid JSON is moved aside to `<file>.corrupt-<unix-seconds>` with a warning in the log, and the
user starts with empty state; the next flush then writes a fresh file instead of overwriting the corrupt one. Other
read errors fail the request and leave the file untouched.

When an account is deleted, its state file is deleted too, and a later account with the same username starts with
empty state. A password change or a move to another target keeps the state.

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

Per user, in the Web UI user list under "Music scrobbling":

* ListenBrainz: paste the user's token and save. The token is validated against the service before it is stored;
  an empty value clears it.
* Last.fm: "Connect" fetches a token, opens the Last.fm authorization page in a new tab, and after approval there
  you return and press "Refresh" to store the session. The pending authorization stays valid for 10 minutes.
  "Disconnect" deletes the stored session.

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
above.

Retries: the worker queue holds 1000 jobs and drops further scrobbles when full. Each submission is sent with a
10-second timeout and up to 5 attempts in total, with exponential backoff (capped at 60 seconds per step) that
honors a server `Retry-After`. Now-playing notes are sent once, without retry. Last.fm skips tracks shorter than
30 seconds, and an invalid-session answer clears the stored Last.fm session instead of retrying.

## Limitations

* Music folders are the library scan directories. Remote media-server catalogs (Jellyfin, Emby, Plex) are not
  exposed over `/rest`.
* Music is not part of the M3U, Xtream or STRM outputs. Those outputs carry the movie and series library only.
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
