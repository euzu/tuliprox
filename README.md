# tuliprox - Self-Hosted IPTV Proxy, Media Gateway and Playlist Processor

![tuliprox logo](https://github.com/user-attachments/assets/8ef9ea79-62ff-4298-978f-22326c5c3d02)

[![Release](https://img.shields.io/github/v/release/euzu/tuliprox)](https://github.com/euzu/tuliprox/releases/latest)
[![Docker pulls](https://img.shields.io/badge/docker_pulls-185k%2B-2496ED?logo=docker&logoColor=white)](https://github.com/euzu/tuliprox/pkgs/container/tuliprox)
[![Downloads](https://img.shields.io/github/downloads/euzu/tuliprox/total)](https://github.com/euzu/tuliprox/releases)
[![Stars](https://img.shields.io/github/stars/euzu/tuliprox?style=flat)](https://github.com/euzu/tuliprox/stargazers)
[![CI](https://img.shields.io/github/actions/workflow/status/euzu/tuliprox/ci.yaml?branch=develop&label=CI)](https://github.com/euzu/tuliprox/actions/workflows/ci.yaml)
[![License](https://img.shields.io/github/license/euzu/tuliprox)](https://github.com/euzu/tuliprox/blob/develop/LICENSE)

**All your sources. One clean catalog. Every player - and your browser.**

tuliprox is a self-hosted media gateway for people who run their own IPTV, media-server, and music setups.
It imports authorized sources, cleans up and reshapes the catalog, decides who may watch what, and publishes
the result in the formats your players already understand. Live TV, movies, series, recordings, and music also
play right in the browser. One service, one Web UI, no database to run.

<p align="center">
  <img src="https://github.com/user-attachments/assets/31a4d739-7ff5-40e0-b2bd-ed9bccc5ecd9" alt="Home page of the web player" width="900">
</p>

> **Legal Notice**
>
> tuliprox does not provide, host, sell, or distribute media content or access credentials.
> Users are solely responsible for ensuring that they have the necessary rights and authorization to access,
> process, proxy, record, or redistribute any media sources configured with tuliprox.
> The software is intended for use with legally obtained and properly authorized content and services.

## Highlights

- **Watch in the browser** - live TV with a programme guide, movies, series, sports, recordings, and past programmes,
  on the desktop and on the phone, without installing an app.
- **Go on where you stopped** - start a film in the browser and go on in a supported app on the TV, or the other way round.
- **One gateway for every source** - Xtream, M3U, Stalker/Ministra, Plex, Emby, Jellyfin, Silo, local media,
  staged catalogs, and plugin inputs in one place.
- **One catalog, every output** - publish the same processed playlist as M3U, Xtream Codes API, HDHomeRun,
  STRM, Subsonic, or Stremio without maintaining separate setups.
- **Streams that keep running** - failover groups switch a running stream to the next source, and shared streams,
  limits, and priorities get the most out of every provider connection.
- **Your own music, radio, and TV channels** - serve a music library to Subsonic apps, and turn local files into
  radio stations and 24/7 TV channels.
- **Set up in the browser** - a setup wizard and an editor for every setting; YAML stays available
  but is never required.
- **Extensible without forking** - sandboxed WebAssembly plugins and an optional MCP server for AI assistants.

## Screenshots

<table>
  <tr>
    <td align="center" width="50%">
      <a href="https://github.com/user-attachments/assets/b435946c-2f61-4278-aa7e-e6ba103fccd4">
        <img src="https://github.com/user-attachments/assets/b435946c-2f61-4278-aa7e-e6ba103fccd4" alt="Live TV with guide"></a><br>Live TV with guide
    </td>
    <td align="center" width="50%">
      <a href="https://github.com/user-attachments/assets/7c202251-b29d-42e8-a139-309fc9b869ca">
        <img src="https://github.com/user-attachments/assets/7c202251-b29d-42e8-a139-309fc9b869ca" alt="Sports"></a><br>Sports
    </td>
  </tr>
  <tr>
    <td align="center" width="50%">
      <a href="https://github.com/user-attachments/assets/942c11ff-54ac-4146-97cb-0850ed77fa7c">
        <img src="https://github.com/user-attachments/assets/942c11ff-54ac-4146-97cb-0850ed77fa7c" alt="Movies"></a><br>Movies
    </td>
    <td align="center" width="50%">
      <a href="https://github.com/user-attachments/assets/fb7aa9bf-e2db-4927-9def-2922bc974171">
        <img src="https://github.com/user-attachments/assets/fb7aa9bf-e2db-4927-9def-2922bc974171" alt="Series"></a><br>Series
    </td>
  </tr>
  <tr>
    <td align="center" width="50%">
      <a href="https://github.com/user-attachments/assets/c6a8d285-8db5-4ccf-8377-8200b1211461">
        <img src="https://github.com/user-attachments/assets/c6a8d285-8db5-4ccf-8377-8200b1211461" alt="Category selection"></a><br>Category selection
    </td>
    <td align="center" width="50%">
      <a href="https://github.com/user-attachments/assets/3dd6ce9e-b849-4cfb-96b8-43e628cc675e">
        <img src="https://github.com/user-attachments/assets/3dd6ce9e-b849-4cfb-96b8-43e628cc675e" alt="Category order"></a><br>Category order
    </td>
  </tr>
  <tr>
    <td align="center" width="50%">
      <a href="https://github.com/user-attachments/assets/7e57d2e3-66bb-4899-b3c9-027d2343a8b9">
        <img src="https://github.com/user-attachments/assets/7e57d2e3-66bb-4899-b3c9-027d2343a8b9" alt="Source editor"></a><br>Source editor
    </td>
    <td align="center" width="50%">
      <a href="https://github.com/user-attachments/assets/9d128da5-4248-41da-b22a-bfca4eafaa6f">
        <img src="https://github.com/user-attachments/assets/9d128da5-4248-41da-b22a-bfca4eafaa6f" alt="Running streams"></a><br>Running streams
    </td>
  </tr>
  <tr>
    <td align="center" width="50%">
      <a href="https://github.com/user-attachments/assets/97ad7979-bfdb-4199-8d07-63c7d19d8c9e">
        <img src="https://github.com/user-attachments/assets/97ad7979-bfdb-4199-8d07-63c7d19d8c9e" alt="Target analytics"></a><br>Target analytics
    </td>
    <td align="center" width="50%">
      <a href="https://github.com/user-attachments/assets/26d65135-e9ac-43f2-a723-477beba0437e">
        <img src="https://github.com/user-attachments/assets/26d65135-e9ac-43f2-a723-477beba0437e" alt="Programme guide"></a><br>Programme guide
    </td>
  </tr>
  <tr>
    <td align="center" width="50%">
      <a href="https://github.com/user-attachments/assets/b60d60d4-6b95-4583-b76b-478854c224b6">
        <img src="https://github.com/user-attachments/assets/b60d60d4-6b95-4583-b76b-478854c224b6" alt="Setup wizard, Easy mode"></a>
      <br>Setup wizard, Easy mode
    </td>
    <td align="center" width="50%">
      <a href="https://github.com/user-attachments/assets/9077007f-d04f-4227-bbab-5290131f53d5">
        <img src="https://github.com/user-attachments/assets/9077007f-d04f-4227-bbab-5290131f53d5" alt="Setup wizard, Expert mode"></a>
      <br>Setup wizard, Expert mode
    </td>
  </tr>
</table>

The pictures show made-up channels, titles and teams.

## At a glance

| Area | What tuliprox gives you |
| :--- | :--- |
| Web player | Live TV, guide, movies, series, sports, recordings, archive, resume, favourites, phone layout |
| Web UI | Setup wizard, editors for every setting, dashboard, playlist explorer, live logs |
| Inputs | Xtream, M3U, Stalker, Plex, Emby, Jellyfin, Silo, local libraries, music, radio, plugins |
| Outputs | M3U/M3U8, Xtream Codes API, HDHomeRun, STRM, Subsonic/OpenSubsonic, Stremio |
| Music | Local music catalog, Subsonic `/rest`, Web UI player, metadata editing, Deezer and MusicBrainz lookups (optional) |
| Radio and TV channels | Radio stations and 24/7 TV channels from local files, over HLS and MPEG-TS |
| Processing | Filtering, mapping DSL, sorting, bulk edits, per-item overrides, EPG matching, curation |
| Streaming | Reverse proxy and redirects, shared MPEG-TS/HLS, cache and prefetch, catchup, failover groups |
| Users | Multi-user gateway, plans, connection limits, priorities, categories, network policies, RBAC |
| Player API | Personal stream management, source switching, DVR, resume watching, delta updates, live events |
| Plugins and AI | Sandboxed WebAssembly plugins, marketplace, SDK, optional MCP server |
| Operations | REST API, scheduler, job queues, health probes, notifications, QoS, stream history, recording manager |
| Storage | Embedded B+Tree engine with WAL - no external database required |
| Deployment | Single Docker image (amd64/arm64), Compose templates, Raspberry Pi, NAS, VPS |

## Features

### Web player

A player for your users, built into the Web UI. Switch it on per user or per plan with `player_features.web_player`.

- **Home page** - unfinished titles first, then favourites, what is on TV now, new movies and series, and the newest
  recordings, with one search over channels, movies, and series.
- **Live TV** - groups, an "All" view, channel search, and a programme guide you can use with the keyboard. In full
  screen the channel list lies over the picture, and a swipe changes the channel on a phone.
- **Past programmes** - on channels with an archive, go back day by day in the guide, click a programme, and jump to
  any point of it.
- **Movies and series** - posters with details and similar titles, sorted by title, rating, year, or date added. The
  next episode starts by itself.
- **Sports** - today's games with scores, their channels, and your favourite teams first, with the
  [Matchday](docs/src/plugins/matchday.md) plugin.
- **Recordings** - watch finished recordings and go on where you left them.
- **Plays what browsers normally refuse** - MKV films with a video codec the browser supports, and unsupported
  sound, are converted while they play. The picture is never re-encoded, so this needs little CPU.
- **Finds a source that works** - if the browser cannot play one source of a failover group, the next one is tried.
  Users with the right to do so choose the source themselves.
- **Your languages** - choose the sound track and subtitles once, and the player remembers them.
- **Full control for the operator** - `web_player.max_streams` limits the streams, and administrators can open the
  player as any user who may use it.

### Web UI and configuration

Everything can be set up and operated in the browser; the YAML files are written for you.

- **Setup wizard** - *Easy* mode from the source to the player login in four steps, *Expert* mode for main
  settings, sources, users, plugins, and MCP.
- **Source Editor** - visual block editor for all input and target types, with drag and drop, block
  selection, batch editing, and bouquet whitelist/blacklist editing.
- **Media server block** - pick Plex, Emby, Jellyfin, or Silo and only that server's fields appear.
- **Failover Groups editor** - review automatic groups, correct them, and build your own.
- **Mappings and Templates editors** - create, edit, and organize the YAML files in the browser, with coloured syntax,
  a live check before saving, and a test run that shows what a mapping changes.
- **Editors for every area** - main settings, reverse proxy and streaming, connection admission,
  schedules, messaging templates, recordings, metadata and probing, HDHomeRun, logging, Web UI, MCP,
  and the panel API.
- **User Management and RBAC Administration** - plans, limits, priorities, category access, output
  clusters, network policies, groups, and permission grants.
- **Plugin Manager** - marketplace with capability review, updates, settings forms, per-plugin logs,
  and plugin-provided pages and panels.
- **Dashboard** - backend status, active streams, system metrics, provider capacity, live graphs, what is new, and the
  provider accounts and users that expire soon.
- **Streams and connections** - who watches what, from where, and with which player, plus the used and free connections
  of every provider account.
- **Play from the lists** - open a channel, movie, or episode right from the Explorer or the streams view.
- **Health banner and maintenance card** - capacity and backend state at a glance, and input
  maintenance from the dashboard with a remark.
- **Update view and Update Details** - per-input actions (Update, Refresh, Force Update, Rescan),
  affected-target selection, quality-guard results, processing order, and failure classification.
- **Playlist Explorer** - tree and gallery views, EPG timeline, text, regex, and field-scoped search
  over every target, and publishing of single channels.
- **Manual item overrides** - correct single channels, movies, or series for one input or one target,
  with validation, conflict checks, and orphan cleanup.
- **Playlist Stats** - per-target counts, input-to-output ratios, largest groups, catchup channels,
  EPG source health, and unmapped-channel CSV export.
- **Stream, history, QoS, and recording views** - bandwidth and player details, reliability analysis,
  and the Download and Recording Manager with retries and queue controls.
- **Live Logs** - standalone log view, plus themes including a color-vision-deficiency-friendly option.
- **Accessible, responsive UI** - runtime-discovered languages with RTL support, resizable panes,
  persisted table layouts, bookmarkable views, keyboard-friendly dialogs, screen-reader improvements,
  and reduced-motion support.

### Inputs and local media

Different upstream technologies feed one catalog, so downstream players never need to understand them.

- **Xtream Codes** - live, VOD, series, catchup, EPG metadata, provider aliases, and CSV batch accounts.
- **M3U/M3U8** - remote or local playlists with headers, credentials, EPG sources, and CSV batch inputs.
- **Stalker and Ministra** - full portal catalogs with MAC, credential, or combined authentication,
  configurable MAG profiles, `create_link` playback resolution, resumable refreshes, and per-alias config.
- **Plex, Emby, Jellyfin, and Silo** - import selected movie and TV libraries as their own categories,
  turn collections into groups, with protected playback and artwork resolved through tuliprox.
- **Plugin inputs** - for example the official `youtube-input` plugin for YouTube channels, playlists,
  and live streams, plus any source added as a WebAssembly plugin.
- **Local Media Library** - scan movies and series from disk recursively, with automatic classification,
  NFO/TMDB/filename metadata, incremental and scheduled rescans, and stable virtual IDs.
- **TV Channels** - a `tv_channel` input turns matching library entries into 24/7 live channels with
  a schedule, served as HLS or MPEG-TS from one encoder per channel.
- **Staged sources** - overlay a prepared live, VOD, or series catalog while the original provider
  keeps delivering the actual streams.
- **Large catalogs stream incrementally** - processing does not need the complete catalog in memory first.

### Music library and Subsonic API

Scan a music folder once and serve the same catalog to music apps, the Web UI player, and live radio.

- **Music scan directories** - `content_type: music` directories catalog audio files (separate
  `supported_audio_extensions` and `supported_vod_extensions` lists); embedded tags win, and names
  without tags derive from folders and file names or a per-directory `name_pattern`.
- **Music inputs** - a `music_library` input emits the catalog tracks as playlist items that target
  filters and mappings can shape; each user sees the music of their own target.
- **Subsonic/OpenSubsonic (`/rest`)** - browse, search, stream, and download for clients such as
  Symfonium, Feishin, Tempo, and Amperfy, with transcoding, cover art, lyrics, and per-user playlists,
  stars, ratings, and play queues (see [Music API](docs/src/configuration/music-api.md)).
- **Explicit `subsonic` output** - a target serves its music only when it carries the output next to a
  music input; the Web UI music API works without the `/rest` switch (`subsonic.enabled`).
- **Web UI music tab and player** - browse home, albums, artists, songs, and playlists; play with a
  reorderable queue, now-playing view with lyrics, seek, and shuffle, previously played history, and
  Spotify playlist/album import.
- **Track metadata editing** - correct title, artist, album artist, album, genres, year, track, and
  disc in the Explorer and upload custom covers per track or per selection; edits stay stored as
  overrides, files stay untouched, and rescans keep them.
- **Optional Deezer artwork** - missing album and artist images (and ambiguous folder names) resolve
  against the public Deezer API with strict matching; embedded and folder art always wins. Similar artists and top
  songs are a second opt-in.
- **Optional MusicBrainz lookup** - fills missing years, genres and covers of albums without touching tags or files.
- **Scrobbling** - optional ListenBrainz and Last.fm forwarding for REST and Web UI playback, with
  per-user play counts and now-playing sharing across clients of the same catalog.

[Local Media Library](docs/src/configuration/local-library.md) covers scan directories, naming patterns,
and the `library`/`music_library` inputs.

### Metadata, EPG, and stream intelligence

- **Multi-source EPG** - define a guide once and use it for several inputs, with priorities, automatic provider
  EPG URLs, ICS/iCalendar converted to XMLTV programmes, and schedules that refresh only the guides.
- **Generated EPG** - a guide built from channel names for event and 24/7 channels, including gap filling.
- **Smart EPG matching** - fuzzy matching between playlist and EPG channels, with normalization,
  optional clearing of invalid IDs, logo overrides, authenticated image proxying, and an in-memory cache.
- **XMLTV timeshift and sync** - configurable guide timeshift with timezone and DST support, async
  processing for large guides, and automatic title synchronization after playlist updates.
- **Background metadata and probing** - provider-slot-aware resolution and FFprobe codec, resolution,
  HDR, and audio-channel detection with configurable fairness and persistent cooldowns.
- **TMDB and IMDb enrichment** - missing TMDB IDs and release info, plus IMDb `Rating` and `Votes`
  filters and quality tags such as `[2160p 4K HEVC HDR TrueHD 7.1]`.
- **Multi-version grouping** - several quality variants of one movie or episode grouped for
  Jellyfin/Emby-style libraries.

### Playlist processing and the Explorer

Providers supply the raw catalog; tuliprox decides what users see and how it is organized.

- **Merging and filtering** - merge inputs into one target and filter with boolean expressions, for
  example `(Group ~ "^DE.*") AND NOT (Name ~ ".*XXX.*")`; target filters can run at the final persist
  stage after EPG, mapping, merging, deduplication, sorting, numbering, and counters.
- **Mapper DSL** - regex renaming with capture groups, variables, `if`/`else`, `for_each`, functions
  such as `replace`, `pad`, `format`, `first`, `capitalize`, `lowercase`, `uppercase`, and `template`,
  counters such as `001`, read-only fields such as `@Input` and `@Type`, and normal or `after_epg` stages.
- **Templates and sorting** - reusable global, inline, and list-based templates (hot-reloaded), a sort
  engine with regex sequences and named groups, accent-independent `match_as_ascii`, Unicode
  normalization, and output filters for the final playlist state.
- **Bouquets and curation** - favourites via `add_favourite(group_name)`, bouquet whitelist/blacklist
  editing in the Web UI, and target-wide Trakt and TMDB Trending curation.
- **Bulk tools** - sequential channel numbering, regex/prefix/suffix rewrites with preview, EPG
  auto-match proposals, shift-range and group selection, one-level undo, and hide/show via the
  `hidden` override (hidden items leave every output but stay manageable in the Explorer).
- **Playlist overrides** - per-item field corrections (including `hidden` and `catchup`) for an input
  or a target, applied in a fixed pipeline order (see
  [Playlist Item Overrides](docs/src/configuration/playlist-overrides.md)).

### Radio stations

Your local catalog becomes continuous live streams - no provider slot is used.

- **Internet radio stations** - a `music_radio` input defines stations with a catalog filter, walk
  order (sequential, shuffle, random), format (`mp3`/`aac`), bitrate, and idle behavior; late listeners
  join at the current track with ICY metadata on request (see [Radio Stations](docs/src/configuration/radio.md)).
- **HLS and MPEG-TS from one encoder** - `.m3u8` serves HLS and `.ts` (including HDHomeRun tunes) a
  continuous MPEG-TS stream; one shared encoder per station serves every viewer, bounded by
  `max_radio_transcodes` and counted against per-user connection limits.
- **Hardware encoding** - `vaapi`, `qsv`, `nvenc`, or `videotoolbox` (macOS only) with
  software `libx264` fallback; the Docker image ships `vaapi`, `qsv`, and `nvenc`.
- **Web UI for stations** - source-editor blocks and dialogs with live filter previews, and
  a Radio shelf and page in the music UI with a live player mode.

### Outputs

Generate several output types from the same processed source at the same time.

| Format | Best for |
| :--- | :--- |
| M3U/M3U8 | IPTV players such as VLC, TiviMate, and iMPlayer |
| Xtream Codes API | Clients expecting live, VOD, series, catchup, EPG, categories, and account info |
| HDHomeRun | Plex, Jellyfin, Emby, and tuner-based integrations with SSDP discovery |
| STRM | Kodi, Jellyfin, and Emby libraries with multi-version support and quality tags |
| Subsonic/OpenSubsonic | Music clients (Symfonium, Feishin, Tempo, Amperfy) over a `subsonic` target output |

### Streaming and connection admission

tuliprox manages stream delivery instead of only converting playlists.

- **Reverse proxy and redirect modes** - hide provider URLs behind tuliprox, or deliver directly where
  overhead matters more; the choice is available per target, per user, and by the network of the player.
- **Signed redirects** - sign redirect URLs so that your own origin or CDN can check them without provider credentials.
- **Shared MPEG-TS and HLS sessions** - several viewers reuse one upstream stream or one server-side
  HLS session while keeping individual leases and accounting.
- **HLS cache, prefetch, and recovery** - manifests, init maps, and segments fetched once and served
  locally, with optional manifest recovery and bounded segment repair for difficult upstreams.
- **Universal catchup** - provider archive and catchup exposed through regular M3U-compatible `.ts` URLs.
- **Failover groups with playback switching** - one channel per live program across inputs, with
  manual source selection and runtime failover for MPEG-TS and live HLS.
- **Bandwidth throttling and channel-switch reservations** - flexible rate limits and slot handling
  that avoid unnecessary waits when zapping.
- **Fallback videos** - configurable placeholders for unavailable channels, exhausted capacity, and
  expired accounts, with an error mode for proxies that handle failures themselves.
- **Admission with priorities** - normal and soft connection limits, soft priority for overflow,
  provider and user priorities, ordered eviction strategies (oldest/newest, optionally per IP),
  instant or held grace periods, and anti-ping-pong protection for reconnect loops.

### Provider resilience and failover

- **Automatic URL failover** - timeouts and server errors move to the next provider URL; `provider://`
  references resolve to the currently active URL, and `playback_provider` extends failover to plain
  `http(s)://` playlist URLs.
- **Resume policy** - choose whether a provider resumes from its last working URL or restarts from the
  first on future requests.
- **DNS handling** - asynchronous resolution with caching and persisted IPs that never overwrite the
  source configuration.
- **Outgoing proxies** - global `proxy:` plus named `proxies:` with per-provider, per-input, and
  per-alias routing (`direct:` bypasses everything), for VPN gateways, corporate proxies, or Gluetun;
  the Web UI shows the effective public IPv4/IPv6 for verification.
- **Accounts at scale** - provider aliases and CSV batch configuration, with per-account tracking.
- **Provider account limits** - shows the connection limit, active connections and expiry each provider account
  reports, flags differences to your config and can lower limits to match.
- **Update quality guards** - per-cluster guards for Xtream, Stalker, and M3U reject suspicious
  live/VOD/series refreshes and keep the last accepted data, reported separately from technical failures.
- **Streams come first** - on Linux playlist updates run with a low priority, so running streams stay smooth on small servers.
- **Parallel where safe** - independent inputs update in parallel while sequential groups protect
  providers that must not be refreshed concurrently; Xtream expiry refresh is throttled, and Stalker
  capability knowledge is reused inside a client session.
- **Maintenance mode** - take an input out of service from the dashboard or REST API: new streams get
  a maintenance video, the last playlist and EPG keep being served, and no subsystem contacts the
  provider until it ends.

### Users, plans, and access control

One instance can serve several virtual endpoints with different access per user.

- **Per-user targets and profiles** - assign each account a processed target and advertise different
  LAN/public server profiles, proxy modes, and output clusters (live, VOD, and series independently).
- **Categories and limits** - bouquet whitelist or blacklist per user, Xtream and M3U category order (provider,
  A-Z, Z-A, or drag and drop), normal and soft connection limits, and connection priorities.
- **Plans** - reusable tiers for capabilities, cluster access, connection limits, and enforced filters;
  users live in versionable configuration or the integrated user database, applied without a restart.
- **RBAC** - fine-grained permissions in nine domains (config, source, user, playlist, library, system,
  epg, recording, maintenance) with independent read/write grants, custom groups, multi-group
  membership, additive resolution, and a compact permission bitmask in JWTs; the built-in `admin`
  group has protected full access.

### Security

- **Authentication** - Argon2 password hashing, JWTs with password-version tracking, sign-in throttling
  by address and username, persistent token revocation, and auth audit events.
- **Request protection** - per-IP rate limiting, trusted proxies, configurable Content Security Policy, and a mandatory
  rewrite secret for stable resource URLs in reverse-proxy mode.
- **Network restrictions** - per-user IPv4/IPv6 CIDR rules and GeoIP country restrictions with secure
  deny behavior when GeoIP data is unavailable (configurable).
- **Secret handling** - sensitive values masked in configuration API responses, credentials kept in
  environment variables or `.env` files, and configurable TLS behavior and upstream header stripping.

### Notifications, stream history, and QoS

- **Event notifications** - Telegram, Discord, Pushover, REST webhooks (HMAC-SHA256 signed), ntfy,
  Gotify, Slack, local commands, and plugin channels, with glob subscriptions, per-channel severity
  and routing, quiet hours, deduplication, rate caps, durable retry and dead-letter tracking, and
  preview/test rendering of Handlebars templates.
- **Playlist change tracking** - alerts when channels in groups you care about appear, disappear, or
  change, filtered by your own group patterns.
- **Expiry reminders** - messages about accounts and users that expire soon, one by one or as a daily summary.
- **Operational events** - provider failures, exhausted pools, priority fallback, connection denial,
  auth activity, reload and task failures, recording lifecycle, and disk alerts with warning/critical
  thresholds, plus event statistics for troubleshooting.
- **Stream history and QoS** - persisted connects, disconnects, preemptions, expiry, and startup
  failures with failure-stage classification, rolling 24-hour, 7-day, and 30-day reliability windows,
  optional shared-HLS origin telemetry (`GET /api/v1/hls/origin-telemetry`), and periodic compaction.

### Recording (DVR)

- **Managed recording library** - record live channels through tuliprox with scheduled and recurring
  rules, conflict preview, provider-aware scheduling, and queue operations (pause, resume, retry,
  edit, cancel).
- **Failover for recordings** - a recording of a failover group moves to the next source when its source ends or stalls.
- **Retention and quotas** - automatic cleanup by age, count, and disk space, per-user quotas, and a
  configurable container format, with hot-reloadable configuration and lifecycle notifications.
- **Crash-safe operation** - startup reconciliation, protected media paths with containment checks,
  real-time Web UI updates, a subsystem health endpoint, and `dvr_doctor` diagnostics.

### Player API and Xtream compatibility

External IPTV players can use gateway features with personal tokens, without admin privileges.

- **Xtream-compatible delivery** - player API for live, VOD, and series with categories, icons, detail
  endpoints, catchup with session tracking, XMLTV endpoints, panel API integration, GET and POST
  handling, virtual IDs, connection and bandwidth info, custom server messages, and multiple
  advertised server profiles.
- **Delta updates for playlists** - a player that stores the lists itself loads only what changed since its last
  download, see [Delta Updates for Playlists](docs/src/player-api-delta.md).
- **Caller stream management** - list your own streams (`/api/v1/me/streams`) and stop playback on
  remote devices to free slots immediately.
- **Failover source switching and diagnostics** - query failover group sources (with redacted health,
  resolution, codec, bitrate, and QoS score), switch running MPEG-TS/HLS streams under the open
  response, and read the `X-Tuliprox-Fallback` header for preemption or capacity hints.
- **Shared-stream joins and split** - discover and join running shared streams (optionally free beyond
  user limits) or split your own stream into a dedicated provider connection with one call.
- **Personal DVR tiers** - plan- and user-configurable levels (`none`, `read`, `private`, `shared`),
  quotas, concurrency limits, deduplicated captures, recurring weekly rules, and completed recordings
  listed as a `Recordings` VOD category in any Xtream player.
- **Resume watching and live events** - one "continue watching" list for apps and the web player, with automatic
  `watched` detection, plus a personal WebSocket for stream-ended, failover-switch, recording-finished, and resync events.
- **Developer specification** - guide and OpenAPI 3.1 file for building players on these interfaces
  ([Player and Integration API](docs/src/player-api.md),
  [OpenAPI](docs/src/api/tuliprox-integration-api.openapi.yaml)).

### Plugins, marketplace, and AI assistants

- **Sandboxed WebAssembly plugins** - inputs, media servers, outputs, pipeline hooks (filtering,
  renaming, mapping, sorting, deduplication, numbering, metadata, EPG, headers, managed channels),
  notification channels, custom Web UI panels and pages, scheduled tasks, HTTP routes, key-value
  storage, and an image cache - with explicit capability approval, memory/CPU/time limits, and
  fail-open isolation so a broken plugin cannot take the gateway down.
- **Marketplace and SDK** - browse, review capabilities, install, update, and configure plugins in the
  Web UI; the Rust SDK provides typed hooks, settings with secrets, and a mock host for tests.
  Bundled examples include `youtube-input` and the `matchday` sports plugin
  ([Matchday](docs/src/plugins/matchday.md)).
- **MCP server for AI assistants** - optional server for Claude Desktop, Cursor, and other MCP clients
  to inspect status, streams, history, QoS, configuration, playlists, media-server libraries, and
  per-target EPG diagnostics; read-only by default, every call checked against the REST permissions,
  with structured results and tool annotations ([MCP Server](docs/src/operator/mcp.md)).
- **Player AI tools** - optional assistant tools (`mcp.player_tools`) for searching visible channels,
  checking guides, scheduling recordings and rules, switching failover sources, and splitting streams.

### Storage, scheduling, and deployment

- **Embedded storage** - versioned 4 KiB slotted-page B+Tree with checksums, adaptive LZ4 compression,
  mmap streaming scans, WAL-protected updates, atomic publication, legacy migration, sorted indexes,
  string interning, and compaction - no PostgreSQL, MySQL, MongoDB, or Redis required.
- **Scheduling and automation** - cron-based playlist updates, guide updates, and library scans with optional target
  selection, job queues you can watch and pause, startup updates, config file watching with hot reload, playlist/provider caching,
  staged-input processing, dependency-aware parallel updates, and the panel API for provisioning.
- **Management interfaces** - REST API for configuration, processing, transfers, recordings, status,
  stream history, QoS, and system information (JSON and CBOR on supported endpoints), plus CLI
  one-shot processing for scripts and CI/CD.
- **Lightweight 24/7 operation** - a single native Rust application with disk-based playlist
  processing, Tokio-based async I/O, low memory overhead on Raspberry Pi, NAS, and small VPS hosts
  (x86 and ARM), hot configuration reloads, an optional runtime liveness watchdog, and separate
  `/healthcheck` and `/ready` probes.
- **Unified Docker image** - `ghcr.io/euzu/tuliprox:latest` on `linuxserver/ffmpeg:version-9.0-cli`
  (amd64/arm64) with hardware-capable FFmpeg (`vaapi`, `qsv`, `nvenc`, `libx264`) for radio
  transcoding; the `tuliprox-alpine` tag remains as an alias of the same image.
- **Operator tooling** - `/api/v1/status`, SSDP/HDHomeRun discovery, database inspection tools,
  `${env:VAR}` interpolation and `.env` loading everywhere, an optional redacted runtime-configuration
  report, UDP log shipping (syslog RFC 5424, RFC 3164, or NDJSON), a configurable outbound
  User-Agent, and a Dev Container/Codespaces setup for development.

## Who tuliprox is for

- **IPTV enthusiasts** - merge providers, normalize names, groups, logos, and EPG, keep only the
  content you want, share limited provider slots, and watch the result in the browser or in your favourite app.
- **Families and shared homes** - every user gets their own channels, favourites, recordings, and watch progress.
- **Self-hosters and homelab users** - one container without a database stack, on a Raspberry Pi, NAS,
  VPS, or home server, with VPN/SOCKS5 routing and health, capacity, disk, and notification monitoring.
- **Multi-user setups** - several virtual endpoints from one instance, with per-user targets, plans,
  categories, limits, priorities, CIDR/GeoIP policies, and RBAC for administration.
- **Developers and power users** - mapper DSL and templates, management REST API, MCP server,
  WebAssembly plugin SDK, signed webhook automation, CLI mode, and database diagnostics.

## Quick start

Start the latest Docker image:

```yaml
services:
  tuliprox:
    container_name: tuliprox
    image: ghcr.io/euzu/tuliprox:latest
    working_dir: /app
    volumes:
      - /home/tuliprox/config:/app/config
      - /home/tuliprox/data:/app/data
      - /home/tuliprox/cache:/app/cache
    environment:
      - TZ=Europe/Paris
    ports:
      - "8901:8901"
    restart: unless-stopped
```

Without configuration files, the server starts in setup mode and prints a one-time setup link with a
`setup_token` query parameter in the server log (`http://<your-host>:8901/?setup_token=<token>`). Open
that logged link in your browser. The setup wizard starts in *Easy* mode: administrator, source,
player access, done. *Expert* mode shows every setting; everything can also be changed in the Web UI
afterwards. See [Getting Started](docs/src/getting-started.md) and
[Installation](docs/src/installation.md) for binaries and details.

## Configuration and secrets

The repository ships demo placeholder configuration only - nothing here is a real credential.

- All major config files support `${env:VAR}` interpolation (`config.yml`, `source.yml`,
  `api-proxy.yml`, `mapping.yml`, `template.yml`); existing process or Docker environment variables
  take precedence over a local `.env` file.
- Provider credentials, webhook secrets, API keys, and tokens can therefore stay outside
  version-controlled configuration; configuration API responses mask sensitive values.
- `config/user.txt` ships with comments only and no default accounts - add accounts locally
  using `tuliprox --genpwd`, and pin `web_ui.auth.secret` (at least 32 random characters) so
  logins survive a restart.
- See [Secrets and Environment Variables](docs/src/configuration/secrets.md) for the full guide.

## Docker templates

Compose building blocks live in [`docker/container-templates`](docker/container-templates/):
[traefik](docker/container-templates/traefik/), [crowdsec](docker/container-templates/crowdsec/),
[gluetun/socks5](docker/container-templates/gluetun/),
[iptv-org-epg](docker/container-templates/iptv-org/), and
[tuliprox](docker/container-templates/tuliprox/) (including Traefik).

## Documentation

The detailed documentation lives in Markdown under `docs/` and renders as a static site
(`make docs`, served with the Web UI build at `/static/docs/`).

- Docs source: [`docs/src/index.md`](docs/src/index.md)
- **[Getting Started](docs/src/getting-started.md)**, [Core Features](docs/src/features.md),
  **[Installation](docs/src/installation.md)**, [Build and Deploy](docs/src/build-and-deploy.md)
- **[Configuration Overview](docs/src/configuration/overview.md)** -
  [Main Config](docs/src/configuration/config.md),
  [Sources and Targets](docs/src/configuration/source.md),
  [API Proxy](docs/src/configuration/api-proxy.md),
  [Streaming and Proxy Behavior](docs/src/configuration/reverse-proxy.md),
  [Local Media Library](docs/src/configuration/local-library.md),
  [Music API](docs/src/configuration/music-api.md),
  [Radio Stations](docs/src/configuration/radio.md),
  [TV Channels](docs/src/configuration/tv-channels.md),
  [Playlist Overrides](docs/src/configuration/playlist-overrides.md),
  [Metadata Update](docs/src/configuration/metadata-update.md),
  [Mapping and Templates](docs/src/configuration/template.md),
  [Failover Groups](docs/src/configuration/failover-groups.md),
  [Player and Integration API](docs/src/player-api.md),
  [Delta Updates for Playlists](docs/src/player-api-delta.md)
- [Examples and Recipes](docs/src/examples-recipes.md),
  [Operations and Debugging](docs/src/operations-debugging.md),
  [MCP Server](docs/src/operator/mcp.md),
  [Troubleshooting and Resilience](docs/src/troubleshooting.md)
- [WebAssembly Plugins](docs/src/plugins/overview.md) -
  [Plugin Quickstart](docs/src/plugins/quickstart.md),
  [Plugin Marketplace](docs/src/plugins/marketplace.md),
  [Connecting a Media Server as a Plugin](docs/src/plugins/media-server-plugins.md),
  [Matchday](docs/src/plugins/matchday.md)

## Project layout

- `backend/` - backend crates; `app/` contains the main server and processing pipeline
- `frontend/` - Yew Web UI
- `shared/` - DTOs and shared logic
- `config/` - example configuration
- `docs/` - Markdown source for the project documentation

## Community and contributing

Questions, ideas, feedback, and contributions are welcome.

[Join the Tuliprox Discord community](https://discord.gg/gkzCmWw9Tf) - and see
[CONTRIBUTING.md](CONTRIBUTING.md) for development setup and pull-request guidance.

## FAQ

**Does tuliprox have a Web UI?**
Yes. Sources, targets, users, mappings, failover groups, schedules, notifications, recordings,
plugins, music, and radio can all be set up in the browser.

**Can I watch in the browser?**
Yes. Users with the web player right get live TV with a guide, movies, series, and recordings in the browser, on the
desktop and on the phone. Administrators can open the player as one of these users.

**Do I need a database server?**
No. tuliprox stores everything in its own embedded storage engine; it runs as a single binary
or container.

**Which players and media servers does it work with?**
Any player that understands M3U/M3U8 or the Xtream Codes API (for example TiviMate, iMPlayer, or
VLC), HDHomeRun clients such as Plex, Jellyfin, and Emby, STRM-based libraries such as Kodi, and
Subsonic/OpenSubsonic music clients such as Symfonium and Feishin. Plex, Emby, Jellyfin, and Silo
can also be used as sources.

**Can it serve my local music, radio, and channels?**
Yes. Scan a music directory and serve it over Subsonic and the Web UI player, turn catalog filters
into always-on radio stations, and build 24/7 TV channels from your own movies and series.

**What happens when a provider fails during playback?**
Provider URLs fail over automatically, and failover groups switch a running live stream to another
provider or account (MPEG-TS and HLS) while the viewer keeps watching.

**Can I extend it?**
Yes, with sandboxed WebAssembly plugins from the built-in marketplace or written yourself with
the Rust SDK.

**How much hardware does it need?**
Very little: it runs on a Raspberry Pi or NAS and stays light on small VPS instances, depending
on workload.

## License

See [`LICENSE`](https://github.com/euzu/tuliprox/blob/develop/LICENSE).
