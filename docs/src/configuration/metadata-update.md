# 📖 Metadata Update & FFprobe (`metadata_update`)

This chapter covers the `metadata_update` block inside `config.yml`, which determines how aggressively or gently
Tuliprox
manages background tasks for resolving metadata and technical stream properties.

Tuliprox utilizes three distinct mechanisms to ensure perfect library quality (especially for Plex/Jellyfin
compatibility):

1. **Resolve (Xtream API):** Fetching missing VOD details (Cast, Director, Plot) directly from the provider's API.
2. **TMDB:** Supplementing missing Genres, Release Years and high-resolution Covers/Backdrops via The Movie Database.
3. **Probe (FFprobe):** Physically opening the stream to analyze the exact A/V codecs (HEVC, H264) and resolution.

## Top-level entries

```yaml
metadata_update:
  cache_path: metadata
  retry_delay: 2s
  worker_idle_timeout: 1m
  max_queue_size: 100000
  no_change_cache_ttl_secs: 3600
  probe_fairness_resolve_burst: 200
  log:
  resolve:
  probe:
  tmdb:
  imdb:
  ffprobe:
```

### Global Options (Flat Keys)

| Parameter                      | Type     | Default      | Technical Impact & Background                                                                                                                                                          |
|:-------------------------------|:---------|:-------------|:---------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------|
| `cache_path`                   | String   | `"metadata"` | Directory where TMDB cache files and metadata are stored. Relative paths are resolved against `storage_dir`. Used by all metadata resolution paths (Xtream VOD/Series, local library). |
| `retry_delay`                  | Duration | `"2s"`       | General minimum wait time when the worker encounters temporary runtime errors (e.g. socket timeout). Prevents very fast retry loops in case of transient network issues.               |
| `worker_idle_timeout`          | Duration | `"1m"`       | Time of inactivity (empty queue) after which the background worker kills itself to free RAM/CPU resources.                                                                             |
| `max_queue_size`               | Int      | `100000`     | RAM Safety Limit: Maximum number of metadata tasks kept in memory per input simultaneously. New tasks are rejected once this limit is reached.                                         |
| `no_change_cache_ttl_secs`     | Int      | `3600`       | How long (seconds) a "No Change" status is cached to avoid unnecessary DB checks across subsequent playlist updates. Identical reason sets are skipped while valid.                    |
| `probe_fairness_resolve_burst` | Int      | `200`        | After 200 consecutive Resolve tasks (API), 1 Probe task (FFprobe) is forcibly prioritized so probes don't starve in large libraries.                                                   |

> **Note on Durations:** Duration fields support `s`, `m`, `h`, `d` or plain seconds (e.g. `30s`, `10m`, `1h`, `7d`).
> Exception: `ffprobe.analyze_duration` and `ffprobe.live_analyze_duration` require explicit unit suffix.
> Size fields support `B`, `KB`, `MB`, `GB`, `TB` or plain bytes.

---

## 1. Logging (`log`)

Controls background worker logging verbosity to monitor the metadata queue status.

```yaml
metadata_update:
  log:
    queue_interval: 30s
    progress_interval: 15s
```

| Parameter           | Type     | Default | Description                                                                                 |
|:--------------------|:---------|:--------|:--------------------------------------------------------------------------------------------|
| `queue_interval`    | Duration | `"30s"` | Interval to log the current queue size and pending task status of the metadata worker.      |
| `progress_interval` | Duration | `"15s"` | Interval for progress reports while tasks are being processed (successful/failed resolves). |

---

## 2. API Resolve Limits (`resolve`)

Controls API requests for pure metadata (Xtream Info / TMDB).

```yaml
metadata_update:
  resolve:
    max_retry_backoff: 1h
    min_retry_base: 5s
    max_attempts: 3
    exhaustion_reset_gap: 1h
```

| Parameter              | Type     | Default | Description                                                                                |
|:-----------------------|:---------|:--------|:-------------------------------------------------------------------------------------------|
| `max_retry_backoff`    | Duration | `"1h"`  | Upper limit for exponential wait time between repeated API failures.                       |
| `min_retry_base`       | Duration | `"5s"`  | Initial wait time on the very first failure before exponential backoff kicks in.           |
| `max_attempts`         | Int (u8) | `3`     | Max attempts per cycle before a resolve task is marked as "exhausted" for the current run. |
| `exhaustion_reset_gap` | Duration | `"1h"`  | Time window after a cycle completes before "exhausted" states are reset for the next run.  |

---

## 3. FFprobe Retries & Limits (`probe`)

Controls technical stream probing retries via FFprobe.

```yaml
metadata_update:
  probe:
    cooldown: 7d
    retry_load_retry_delay: 1m
    retry_backoff_step_1: 10m
    retry_backoff_step_2: 30m
    retry_backoff_step_3: 1h
    max_attempts: 3
    backoff_jitter_percent: 20
    user_priority: 127
```

| Parameter                | Type     | Default | Description                                                                                                                                                       |
|:-------------------------|:---------|:--------|:------------------------------------------------------------------------------------------------------------------------------------------------------------------|
| `cooldown`               | Duration | `"7d"`  | Hard lock time (cooldown) after probe attempts are exhausted. The stream is ignored for this period to protect the provider.                                      |
| `retry_load_retry_delay` | Duration | `"1m"`  | Wait time before re-attempting to load the internal `metadata_retry_state.db` after a load failure.                                                               |
| `retry_backoff_step_1`   | Duration | `"10m"` | Wait time after the 1st FFprobe failure.                                                                                                                          |
| `retry_backoff_step_2`   | Duration | `"30m"` | Wait time after the 2nd FFprobe failure.                                                                                                                          |
| `retry_backoff_step_3`   | Duration | `"1h"`  | Wait time from the 3rd FFprobe failure onwards.                                                                                                                   |
| `max_attempts`           | Int (u8) | `3`     | Max failures to probe a stream before it enters global long-term cooldown.                                                                                        |
| `backoff_jitter_percent` | Int (u8) | `20`    | Random time deviation in percent (Jitter) so parallel retries don't hit the provider at the same second.                                                          |
| `user_priority`          | Int (i8) | `127`   | Priority of the probe task on the Unix Nice-Scale. `127` is the absolute lowest. Probes at 127 are immediately cancelled/preempted if a real user needs the slot. |

---

## 4. TMDB API Integration (`tmdb`)

Controls how Tuliprox interacts with The Movie Database API.

```yaml
metadata_update:
  tmdb:
    enabled: false
    api_key: "YOUR_KEY"
    rate_limit_ms: 250
    cache_duration_days: 30
    language: en-US
    cooldown: 7d
    match_threshold: 86
```

| Parameter             | Type      | Default      | Description                                                                                    |
|:----------------------|:----------|:-------------|:-----------------------------------------------------------------------------------------------|
| `enabled`             | Bool      | `false`      | Global master switch for TMDB resolution.                                                      |
| `api_key`             | String    | *(Internal)* | Your own TMDB API Key. If omitted, Tuliprox uses a built-in default placeholder.               |
| `rate_limit_ms`       | Int (u64) | `250`        | Minimum wait between TMDB API calls to prevent IP rate-limiting or bans (milliseconds).        |
| `cache_duration_days` | Int (u32) | `30`         | How long successful TMDB results are kept in the cache. Use `0` for permanent caching.         |
| `language`            | String    | `"en-US"`    | Preferred metadata language (e.g., `"de-DE"`) for plot and titles.                             |
| `cooldown`            | Duration  | `"7d"`       | Lock time for a movie if the TMDB search was successful but returned "no match" for the title. |
| `match_threshold`     | Int (u16) | `86`         | Minimum similarity score (Jaro-Winkler) for a result to be accepted as a valid "Match".        |

---

## 4a. Deezer Artwork Lookup (`deezer`)

Opt-in artwork lookup for music albums and artists without images. The public Deezer API needs no key.
After a library scan (and when the lookup is enabled), a background job looks up only albums without
artwork and artists without an image. Embedded and folder art always wins and is never replaced.

```yaml
metadata_update:
  deezer:
    enabled: false
    rate_limit_per_sec: 5
    cache_days: 30
    similar_artists: false
```

| Parameter             | Type   | Default | Description                                                                                  |
|:----------------------|:-------|:--------|:---------------------------------------------------------------------------------------------|
| `enabled`             | Bool   | `false` | Global switch for Deezer artwork lookups. No requests run while disabled.                    |
| `rate_limit_per_sec`  | Int    | `5`     | Maximum requests per second (1 to 10).                                                       |
| `cache_days`          | Int    | `30`    | Days a miss stays cached before it is retried. Hits stay cached until the names change.      |
| `similar_artists`     | Bool   | `false` | Also look up similar artists and top songs of every artist in the library.                   |

The same job first resolves ambiguous single folders (see [Music names](./local-library.md)): up to five
sampled tracks per folder vote, with the same strict matching and the same rate limit and stop rules, whether
the folder is the artist or the album. A folder decision is stored in the same cache file and recomputed only
when the folder's file names change or a miss is older than `cache_days`; the artwork pass then runs with the
resolved artist and album names. Scan directories with a `name_pattern` are never resolved: no folder requests
run for their files and stored decisions never override their pattern-derived names. With `enabled: false` the
job sends no requests at all and names stay as derived.

Matching is strict and never guesses: the artist must match exactly after folding case and diacritics and
removing punctuation, and the album or track title must be equal or contain the other side with a length
ratio of at least 0.8. Only artist, title and album strings are sent to Deezer; no other data leaves the
server. Downloaded images (JPEG or PNG, at most 2 MiB) are stored below the metadata cache path in the
`deezer` directory and serve as album and track covers and artist images in the Web UI and in Subsonic
`getCoverArt` and artist info. HTTP 429 and 5xx answers stop the run; one job runs at a time.

With `similar_artists: true` the job then asks for the similar artists and the top songs of every artist, three
requests per artist and only with the artist name. Players use the answers for similar artists, top songs and artist
radio, see [Music API](./music-api.md). An answer is kept for `cache_days` (at least one day). The first run over a
large library takes a while: 1000 artists need about ten minutes at the default rate. A new scan or a restart does not
start it over, the job continues with the artists that are missing. The data lives in `deezer/relations.db` and is read
from disk per request.

The dashboard credits dialog shows an "Artwork lookup: Deezer" note while the lookup is enabled.

## 4b. MusicBrainz Album Lookup (`musicbrainz`)

Opt-in lookup for music albums without a year, a genre, a cover or a MusicBrainz release group id. The data comes from
[MusicBrainz](https://musicbrainz.org), the covers from the [Cover Art Archive](https://coverartarchive.org). Neither
needs a key.

```yaml
metadata_update:
  musicbrainz:
    enabled: false
    cache_days: 90
```

| Parameter    | Type | Default | Description                                                                            |
|:-------------|:-----|:--------|:---------------------------------------------------------------------------------------|
| `enabled`    | Bool | `false` | Global switch for the album lookup. No requests run while disabled.                    |
| `cache_days` | Int  | `90`    | Days until an album that still misses something is looked up again (at least one day). |

The lookup only fills empty fields. Tags, your own edits, embedded and folder covers and Deezer covers always win, and
the media files stay untouched. The MusicBrainz artist id is filled as well, for players that show or use it. An album
keeps its id, its ratings and its play counts.

The job runs after a library scan, behind the Deezer job. MusicBrainz allows one request per second, and an album needs
one or two, so 1000 incomplete albums take about half an hour. Finished albums are stored in steps of 20: a restart or a
new scan continues with the albums that are missing. The artist and the title must match after folding case, diacritics
and punctuation. Only artist and album names leave the server. HTTP 429 and 5xx answers stop the run until the next one.

Records and covers live in the `musicbrainz` directory below the metadata cache path. The entry of an album that left
the library is removed together with its cover. The dashboard credits dialog names both sources while the lookup is
enabled.

## 4c. Last.fm Artist Info (`lastfm`)

Opt-in artist biographies and similar artists from [Last.fm](https://www.last.fm) for the Subsonic music API. The job
uses the API key of `subsonic.scrobbling.lastfm` (see [Music API](./music-api.md)), also while scrobbling itself is off.
The key is not part of this block. Without it the job sends nothing and warns once per run.

```yaml
metadata_update:
  lastfm:
    enabled: false
    cache_days: 30
    language: en
```

| Parameter    | Type   | Default | Description                                                                           |
|:-------------|:-------|:--------|:--------------------------------------------------------------------------------------|
| `enabled`    | Bool   | `false` | Global switch for the Last.fm lookup. No requests run while disabled.                 |
| `cache_days` | Int    | `30`    | Days a stored answer is kept before it is asked again (at least one day).             |
| `language`   | String | `"en"`  | Two-letter language (`en`, `de`, ...) of the biography. Invalid values are rejected.  |

After a library scan, behind the Deezer job, a background job asks Last.fm for every artist without a fresh record:
at most two requests per artist, and only the artist name leaves the server. The biography (plain text, at most
8 KiB), the Last.fm link and up to 50 similar artists are stored below the metadata cache path in the `lastfm`
directory, one file per language, and read per request; the music index is not rebuilt for them. Rate limit, offline and invalid-key answers
stop the run until the next one. An artist Last.fm does not know is stored as a miss for `cache_days`. With
`enabled: false` the stored records are not used. Players use the answers in `getArtistInfo`, `getArtistInfo2` and
`getSimilarSongs`, see [Music API](./music-api.md).

## 5. IMDb Ratings (`imdb`)

Downloads the official IMDb ratings dataset into a local index and exposes the rating and the vote count to filters.
The feature is opt-in, needs no API key and works independently of TMDB.

```yaml
metadata_update:
  imdb:
    enabled: false
    url: https://datasets.imdbws.com/title.ratings.tsv.gz
    min_votes: 1000
    rating_source: imdb_then_provider
    replace_rating: false
```

| Parameter        | Type   | Default                                            | Description                                                                                                      |
|:-----------------|:-------|:---------------------------------------------------|:-----------------------------------------------------------------------------------------------------------------|
| `enabled`        | Bool   | `false`                                            | Master switch for the IMDb ratings. When disabled, the table is never read.                                      |
| `url`            | String | `https://datasets.imdbws.com/title.ratings.tsv.gz` | Download source of the dataset. An empty value uses the default URL.                                             |
| `min_votes`      | Int    | `1000`                                             | IMDb ratings with fewer votes are ignored. `0` keeps all ratings.                                                |
| `rating_source`  | String | `"imdb_then_provider"`                             | Selects the effective rating; the values are listed in [Rating Sources](#rating-sources).                        |
| `replace_rating` | Bool   | `false`                                            | `true` writes the effective rating to the Xtream output fields `rating` and `rating_5based`.                     |

### Download & Storage

Tuliprox downloads the official IMDb non-commercial dataset `title.ratings.tsv.gz`. It has about 8 MB, contains about
1.5 million titles and is refreshed by IMDb once per day.

The table is stored as `imdb_ratings.db` in the storage directory, as a B+Tree. It is read only during a playlist
update: the run loads it into memory once, or, with `disk_based_processing: true`, queries it on disk and loads
nothing. Between updates the table uses no memory. If the file is missing at startup, one background download starts
and startup continues without waiting for it.

A failed, truncated or non-gzip download never blocks a playlist update; the last good table stays in place. A new
table with less than half the rows of the current table is rejected. Without any table the feature does nothing and
logs a warning.

Each update uses the latest stored table, which is only as fresh as the last successful download; without a
scheduled refresh, or when a refresh fails, the last good table stays in use, so operators must refresh it (schedule
`ImdbRatingsUpdate` or manual update) to get newer ratings.

### IMDb ID Sources

Tuliprox resolves the IMDb id (`tt1234567`) of a VOD or series entry in this order:

1. Title tags such as `imdbid-tt6549510`, `[tt6549510]` or `imdb=tt6549510`. The first id wins; the digits need at
   least 7 characters.
2. Provider data and media-server provider ids (Plex, Emby, Jellyfin).
3. TMDB external ids (movie and TV) found by the background metadata resolution.
4. Local library NFO or TMDB metadata.

An entry whose IMDb id comes only from TMDB receives its rating on the playlist update after the background metadata
resolution found the id. Title tags and provider ids work on the first update.

### Rating Sources

The result of the rating lookup is the **effective rating**:

* `imdb_then_provider` (default): the IMDb rating when its votes reach `min_votes`, else the item's own rating (the
  provider rating; for local library items the NFO or TMDB rating), else no rating. This is the same approach as the
  Jellyfin IMDb rating updater.
* `imdb_then_tmdb_then_provider`: the IMDb rating when its votes reach `min_votes`, else the TMDB `vote_average` rating
  stored during TMDB enrichment (for VOD and series items when `metadata_update.tmdb.enabled` is `true` and the input
  enables `resolve_tmdb`), else the provider rating, else no rating. Items that already have a TMDB id and release date
  are also queued for TMDB enrichment when their TMDB rating is still missing. With background resolving, an item that
  TMDB cannot rate is retried only after the TMDB cooldown or when its source changes; without it, every update
  looks it up again. Ratings outside `(0, 10]` (such as TMDB `0.0` for unvoted titles) are treated as missing.
* `imdb`: only IMDb ratings that pass `min_votes`; every other item stays unrated. Use `Rating IS EMPTY` in a filter
  to find these items.
* `provider`: the provider rating only. The filter fields still work.

When IMDb is disabled, the effective rating is the provider rating.

A provider rating counts for the effective rating only when it is above `0` and at most `10`. Values outside this
range (some providers send negative numbers or values above 10) are treated as missing for the effective rating, so
`imdb_then_provider` leaves the effective rating empty unless IMDb has a rating. The raw provider `rating` field in
the Xtream output is passed through unchanged.

### Why `min_votes` Matters

IMDb shows a rating from 5 votes, so obscure titles with a few dozen fan votes reach 8 or 9. The default `min_votes` of
`1000` removes that long tail; the IMDb Top 250 itself requires 25,000 votes. `min_votes` is the main tuning knob.
Example: *Kill Em All 2* (2024, `tt6549510`) has 4.2 on IMDb and 6.8 on TMDB.

### Rating and Votes in Filters

The filter DSL exposes two fields:

* `Rating` — the effective rating from 0 to 10 with one fraction digit.
* `Votes` — the raw IMDb vote count, not limited by `min_votes`.

Series use the series rating. Episode ratings are not supported.

* `Rating > 6`
* `Rating >= 6.5 AND Votes >= 5000`
* `Type = movie AND (Rating >= 7 OR Rating IS EMPTY)`

The same values are also exposed as read-only `@rating` and `@votes` fields in
[mapping DSL](mapping-dsl.md#21-the-mapper-dsl-mapper) scripts.

See [Filter](source.md#322-filter) for the complete operator syntax.

### Xtream Output

With `replace_rating: true`, Tuliprox writes the effective rating to the Xtream output fields `rating` and
`rating_5based` (`rating / 2`), so clients show it. With `false` (the default), the Xtream output stays unchanged.

### Playlist Explorer

The playlist explorer shows the effective rating in the rating column, on the poster badge, in the sort order and in
the minimum-rating filter. The tooltip names the source, for example `IMDb 4.2 · 12,345 votes` or `Provider 6.8`.
The detail panel lists the provider rating (editable through overrides) and the IMDb rating with its vote count,
and marks the effective one.

### Schedule

Refresh the index with the schedule type `ImdbRatingsUpdate`:

```yaml
schedules:
  - schedule: "0 0 4 * * * *"
    type: ImdbRatingsUpdate
```

The aliases `imdb_ratings_update` and `imdb` are accepted. A daily run is the recommended default. The schedule type
requires `metadata_update.imdb.enabled: true`.

In the Web UI, the metadata update configuration page has an IMDb section, and the schedule editor offers the new
type.

### Manual Update

A manual ratings download can be triggered in the Web UI via the **Update IMDb ratings** button in the playlist update
view, by sending a `GET /api/v1/imdb/update` request over the REST API, or through the `update_imdb_ratings` MCP tool.
A download in progress returns `409 Conflict`.

> **License:** The IMDb datasets are for personal and non-commercial use only. See
> [IMDb non-commercial datasets](https://developer.imdb.com/non-commercial-datasets/). The operator is responsible
> for compliance.

---

## 6. FFprobe Process Rules (`ffprobe`)

Detailed settings for the technical stream analysis process.

```yaml
metadata_update:
  ffprobe:
    enabled: true
    timeout: 60
    analyze_duration: 10s
    probe_size: 10MB
    live_analyze_duration: 5s
    live_probe_size: 5MB
```

| Parameter               | Type      | Default  | Description                                                                                                        |
|:------------------------|:----------|:---------|:-------------------------------------------------------------------------------------------------------------------|
| `enabled`               | Bool      | `false`  | Global master switch for ALL stream probing. Must be `true` for input flags like `probe_vod` to work.              |
| `timeout`               | Int (u64) | `60`     | Hard timeout (in seconds) for the OS FFprobe process. Prevents zombie processes.                                   |
| `analyze_duration`      | Duration  | `"10s"`  | Passes `-analyzeduration` to FFprobe for VODs/Series. *Warning: Requires unit suffix (`s`, `m`)!*                  |
| `probe_size`            | Size      | `"10MB"` | Passes `-probesize` to FFprobe for VODs/Series (Data Limit). Supports units like KB, MB, GB.                       |
| `live_analyze_duration` | Duration  | `"5s"`   | Stricter time limit for Live-TV streams to minimize latency and provider traffic. *Warning: Requires unit suffix!* |
| `live_probe_size`       | Size      | `"5MB"`  | Stricter data limit for Live-TV streams.                                                                           |

**Why are there 4 FFprobe fields?**
`ffprobe.analyze_duration` + `ffprobe.probe_size` are the default pair for non-live probes (VOD/Series).
`ffprobe.live_analyze_duration` + `ffprobe.live_probe_size` are the live-specific pair for all live probes.
This split is intentional because live probing usually needs lower values (less provider load / lower latency),
while VOD/Series can use higher values for better metadata extraction quality.

---

## Global Activation of Video Analysis & TMDB API Fallback

While `metadata_update` section in config.yml configures the global behavior, you must explicitly activate analysis per
input.

**Input Config (`source.yml`):**

```yaml
inputs:
  - name: my-provider
    type: xtream
    options:
      # Attempts to resolve missing TMDB IDs and Release Date via TMDB API based on title
      resolve_tmdb: true
      # Probes movies and series episodes if video/audio info is missing in provider data
      probe_vod: true
      probe_series: true
```

**Target Config (`source.yml`):**
If `add_quality_to_filename` is set for STRM output, the analyzed quality tags are used in filenames.

```yaml
targets:
  - name: my-library
    output:
      - type: strm
        directory: /media/strm
        style: jellyfin
        # Adds tags like [2160p 4K HEVC HDR] to the filename
        add_quality_to_filename: true
        # Groups different versions of the same movie into one folder (based on TMDB ID)
        flat: true
```

> **Note on Probing:** Probing respects the `max_connections` limit of your provider input.
> If no connection slot is available, the item is skipped and retried during the next update cycle.

### Glossary & Data Types

To ensure precise configuration, the following terms and data formats are used throughout
the metadata module:

#### Special Data Types (Strings)

* **Duration:** Specifies time intervals. Supported units are `s` (seconds), `m` (minutes), `h` (hours), and `d` (days).
  * *Example:* `3600` (plain seconds) or `1h` (suffixed).
  * *Note:* `ffprobe.analyze_duration` strictly requires a unit suffix.
* **Size:** Specifies data volumes for stream analysis. Supported units are `B`, `KB`, `MB`, `GB`, and `TB`.
  * *Example:* `10485760` (plain bytes) or `10MB` (suffixed).

#### Terminology

* `Resolve task`: A metadata job that fetches or enriches item metadata (e.g., VOD/Series details, TMDB IDs, or release
  dates) via provider APIs or TMDB.
* `Probe task`: A technical analysis job that physically inspects stream properties (codecs, resolution, audio tracks)
  using the FFprobe engine.
* `TMDB cooldown`: A per-item lock set when a TMDB lookup completes successfully but returns "no match."
  This prevents redundant API calls for items not found on TMDB.
* `Attempt`: A single execution try of a task. If it fails, the attempt counter for that specific item is incremented.
* `Retry`: A subsequent re-attempt of a failed task after a waiting period.
* `Backoff delay`: The waiting time before the next retry is allowed after a failure.
* `Exponential backoff`: A strategy where the `backoff delay` grows with each failed attempt (e.g., 5s, 10s, 20s) up to
  a configured `max_retry_backoff`.
* `Jitter`: A small random variation added to the backoff delay to prevent "thundering herd" issues, where hundreds of
  tasks retry at the exact same millisecond.
* `Transient error`: A temporary failure (e.g., socket timeout, 502 Bad Gateway) that is likely to resolve itself in a
  future attempt.
* `Exhausted`: The state reached when `max_attempts` for a task type are met. The task will not be retried within the
  current cycle.
* `Cooldown`: A mandatory skip period applied after a task is **Exhausted** (primarily used for Probes). No retries are
  allowed until this period expires.
* `Update cycle`: A full metadata processing run for a specific input, spanning from the first queued item to the point
  where the queue is idle.
* `Resolve exhaustion reset gap`: The time window after a cycle completion after which "Exhausted" states for resolve
  tasks are cleared for the next run.
* `Pending queue`: The in-memory list of metadata tasks currently waiting for an available background worker slot.
* `Worker idle timeout`: The duration a metadata worker stays active without work before shutting down to release system
  resources.

> **Persistence:** All retry, exhaustion, and cooldown states are persisted per input in the `metadata_retry_state.db`.
> This ensures that Tuliprox remembers the status of broken streams across server restarts.

&nbsp;

## Additional Information

Tuliprox is not just a proxy; it is a highly intelligent **Playlist Processing Engine**. A core part of this is the
asynchronous
update and metadata process that loads information from the provider, updates local databases, and fully automatically
supplements
missing metadata.

### 1. The Complete Processing Pipeline

When a playlist update starts (via Scheduler, API, or Boot), Tuliprox runs this pipeline:

1. **Download & Cache Check:** For each configured `input`, it checks if provider data needs re-downloading (controlled
   by
   `cache_duration`).
2. **Input Storage (B+Tree):** The raw data (M3U, Xtream categories) is written to a local, extremely fast B+Tree
   database
   (`input_name.db`). This drastically saves RAM.
3. **Target Processing:** For each defined `target` (output playlist), data is loaded from the input and routed through
   the
   pipeline (`processing_order`, e.g., Filter ➔ Rename ➔ Map).
4. **Metadata Resolve & Probe:** Tuliprox analyzes the filtered entries. If data is missing (e.g., TMDB IDs, Video
   Codecs),
   these are dispatched as "Jobs" to the `MetadataUpdateManager`.
5. **Target Storage & EPG:** The finished playlist is written to the Target databases. Only then is XMLTV EPG data
   matched and
   assigned.

---

### 2. The `MetadataUpdateManager` (Architecture)

The `MetadataUpdateManager` is an asynchronous background engine (if `resolve_background: true` is set on the input)
that
prevents blocking the main playlist update.

#### Architecture & Logic

* **Per-Input Worker:** A dedicated, isolated *Tokio Task (Worker)* is started for each Provider-Input. This prevents a
  slow
  provider from blocking another.
* **Task-Merging:** If a stream requires both TMDB info and an FFprobe, they are merged into a single Task.
* **Rate-Limiting & Connection-Locks:** The manager strictly respects the `max_connections` of your input. An FFprobe (
  Stream
  Analysis) is *only* initiated if a provider connection is free. A probe task runs at the absolute lowest priority
  (`user_priority: 127`). If a real user starts streaming, the FFprobe process is **immediately aborted/preempted** to
  free the
  slot for the user!
* **Smart Retry & Cooldown:** If a fetch or probe fails (e.g., HTTP 502), an exponential backoff with Jitter (random
  deviation)
  kicks in. If the max attempts (`max_attempts`) are reached, the task enters a global cooldown (e.g., 7 days) to stop
  harassing the provider.
* **Persistence (Retry State):** The status of failed tasks is stored locally in `metadata_retry_state.db`. A server
  restart
  does not cause Tuliprox to immediately bombard the provider with requests for broken streams.
* **Cascading Updates:** Once a worker collects a batch of metadata, it saves it in the Input DB and immediately
  *cascades*
  (inherits) the updates into all Target DBs, without requiring a full playlist rebuild.

---

### 3. Metadata Collection Mechanisms

#### How is a stream queued for analysis?

Tuliprox checks every stream for completeness (`has_details()`). A task is queued if the switches in `inputs.options`
are
active **and** one of these conditions is met:

* **Info-Resolve (VOD/Series):** Missing provider info (Cast, Plot, Director) retrievable via Xtream API
  (`get_vod_info` / `get_series_info`).
* **TMDB/Date-Resolve:** Missing `tmdb_id` or `release_date`.
* **Probing (FFprobe):** * VOD/Series: Missing technical A/V parameters (`video_codec`, `audio_codec`, `resolution`).
  * Live-TV: The `last_probed_timestamp` is older than `probe_live_interval_hours`.

#### Collection Engines

* **Release Year / Date (PTT):** Tuliprox uses a highly optimized internal parser
  (`PTT` - Parse Torrent Title). It locally analyzes the stream name and extracts the year
  (e.g., from *"My Movie (2023)"*). If this fails, it queries the TMDB API.
* **TMDB Information:**
  Via TMDB API and a Jaro-Winkler distance comparison (similarity scoring),
  it fetches IDs, release years, covers, backdrops, genres, directors, and actors.
* **Video & Audio (FFprobe):**
  Tuliprox briefly opens the stream via `ffprobe`. It extracts and normalizes:
  * *Resolution:* SD, 720p, 1080p, 1440p, 4K, 8K
  * *Video:* Codec (H264, HEVC, AV1), Bit-Depth (8bit, 10bit), Dynamic Range (HDR10, Dolby Vision, HLG)
  * *Audio:* Codec (AAC, AC3, EAC3, DTS, TrueHD) and Channels (2.0, 5.1, 7.1)
  * Tuliprox uses these tags later for the `add_quality_to_filename` target feature
    (e.g., `My Movie [2160p 4K HEVC HDR].strm`).
* **Seasons & Episodes:**
  For series, the Xtream API delivers a structure of seasons and episodes.
  Tuliprox "flattens" these into individually playable streams (`PlaylistItemType::Series`).
  Each episode is treated **individually** during probing, as codecs and resolutions
  can change from episode to episode.

---

## Metadata queue view

The web UI sidebar entry **Metadata Queue** (Playlist section) shows the live metadata
work queue. Listing and statistics need the `PlaylistRead` permission; the actions need
`PlaylistWrite`.

The header shows the pending count per type (resolve VOD, resolve series, probe live,
probe VOD, probe series, sampling), the processed rate per minute, the errors of the last
hour, the age of the oldest pending entry, and the pause state. It also states that
pauses are runtime state and end on restart.

Filters narrow the list by input, type, the TMDB reason flag, and a regex on the title,
the input name, or the group (never the stream URL). The table shows type, input, title,
group, TMDB, and the age of each entry. Rows can be selected by checkbox, by page, or
with "select all matches" for the current filter.

Actions:

* **Delete** removes the selected entries. An entry that is already gone counts as skipped.
* **Ignore** removes the selected entries and suppresses their re-enqueue for the usual
  cooldown, so a playlist update does not queue them again right away.
* **Pause / resume** stops or restarts processing globally, per type, or per input.
  Enqueueing continues while paused, and a running entry finishes. Sampling rows offer
  only the pause of their input.

Bulk actions report how many entries matched and how many were skipped. The page
re-reads itself when the queue changes on the server.
