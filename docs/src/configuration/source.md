# 🔌 Pillar 2: `source.yml` (Inputs, Panel API & Targets)

The `source.yml` serves as the central orchestration hub for all data flows within Tuliprox.
It defines the lifecycle of a stream—from the upstream provider to the end-user device—through three primary
architectural layers:

* **`providers` (Resilience Layer):** Defines backend endpoints and failover logic.
  Use this to implement intelligent URL rotation and ensure high availability across multiple mirrors.
* **`inputs` (Ingestion Layer):** Manages upstream data sources. This layer handles credential management, connection
  pooling via **Aliases**,
  and automated account lifecycle management through **Panel API** integration.
* **`sources` & `targets` (Egress Layer):** The final mapping stage where ingested data is filtered, transformed,
  and routed to specific **Targets** (M3U, Xtream, Strm or HDHomeRun) for consumption by end devices.

## Top-level entries

```yaml
templates:
provider:
epg_sources:
inputs:
sources:
```

| Block         | Description                                                           | Link                                                       |
|:--------------|:----------------------------------------------------------------------|:-----------------------------------------------------------|
| `templates`   | *(Legacy)* Inline templates for filter macros. Prefer `template.yml`. |                                                            |
| `provider`    | Provider Failover & DNS Rotation definitions.                         | [See section](#1-provider-failover--dns-rotation-provider) |
| `epg_sources` | EPG sources. Inputs use them by name.                                 | [See section](#named-epg-sources-epg_sources)              |
| `inputs`      | Data Sources (Providers, Files, Batches, Library).                    | [See section](#2-inputs-data-sources-inputs)               |
| `sources`     | Routing logic combining inputs to output targets.                     | [See section](#3-routing--targets-sources)                 |

---

## 1. Provider Failover & DNS Rotation (`provider`)

Tuliprox includes a robust failover engine for unstable IPTV providers. You can define backup URLs and intelligent IP
rotation.

Define a `provider` block globally in `source.yml` to specify multiple backup URLs:

```yaml
provider:
  - name: my_failover_provider
    urls:
      - http://primary.example.com
      - http://backup.example.com
    provider_url_selection_policy: resume_last_working  # or restart_from_first
    dns:
      enabled: true
      refresh_secs: 300
      prefer: ipv4  # system, ipv4, ipv6
      schemes: [ http, https ]
      keep_vhost: true
      max_addrs: 2
      on_resolve_error: keep_last_good  # or fallback_to_hostname
      on_connect_error: try_next_ip     # or rotate_provider_url
      overrides:
        "primary.example.com":
          - 203.0.113.10
```

### Provider Parameters (`provider[]`)

| Parameter                       | Type   | Default               | Technical Impact                                                                                                                                                                                             |
|:--------------------------------|:-------|:----------------------|:-------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------|
| `name`                          | String | required              | Internal provider identifier referenced by `provider://<name>` URLs. Must be unique within the provider list.                                                                                                |
| `urls`                          | List   | required              | Ordered failover URL list for this provider. Tuliprox rotates through these URLs within a request when failover is triggered.                                                                                |
| `provider_url_selection_policy` | Enum   | `resume_last_working` | Controls how a new request chooses its starting URL. `resume_last_working` starts at the last successful URL. `restart_from_first` always begins again at `urls[0]` and only fails over within that request. |
| `dns`                           | Object | unset                 | Optional DNS/IP rotation settings for the provider. See the table below.                                                                                                                                     |

Note: Outgoing proxy routing for a provider is configured centrally under [`proxies:`](./config.md#named-outgoing-proxies-proxies)
in `config.yml`, not inside `provider[]`.

### DNS Rotation Parameters (`provider.dns`)

| Parameter          | Type | Default          | Technical Impact                                                                                                                                                                              |
|:-------------------|:-----|:-----------------|:----------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------|
| `refresh_secs`     | Int  | `300`            | The interval in seconds the background task resolves the hostnames. (Minimum effective value is 10).                                                                                          |
| `prefer`           | Enum | `system`         | Which IP protocol to prefer during DNS resolution. Options: `system`, `ipv4`, `ipv6`.                                                                                                         |
| `max_addrs`        | Int  | `None`           | Hard limit on the number of resolved IPs to retain per host.                                                                                                                                  |
| `schemes`          | List | `[http, https]`  | The HTTP schemes that IP connection rotation applies to.                                                                                                                                      |
| `keep_vhost`       | Bool | `false`          | If `true`, the `Host` header retains the original `hostname[:port]`. If `false`, it uses `IP[:port]`. Essential for reverse proxies upstream!                                                 |
| `on_resolve_error` | Enum | `keep_last_good` | Policy on DNS resolution failure. Options: `keep_last_good` (uses cached IPs), `fallback_to_hostname` (clears cache, forcing host lookup).                                                    |
| `on_connect_error` | Enum | `try_next_ip`    | Policy on TCP connection failure. Options: `try_next_ip` (cycles to the next resolved IP for the same host), `rotate_provider_url` (instantly fails over to the next URL in the `urls` list). |

### 1.1 DNS Resolved IP Persistence

Resolved IPs are persisted to `{storage_dir}/provider_dns_resolved.json` (not to `source.yml`).
This file is written atomically after each DNS refresh cycle and read at startup to seed DNS caches before the
background resolver
completes its first cycle.
On config hot-reloads, DNS caches are carried over from previous provider instances so that resolved IPs are available
immediately.

### Failover Triggers

Tuliprox automatically switches URLs or DNS IPs on failure.
Failover **DOES** occur on:

* Network Timeouts
* HTTP 5xx errors (500, 502, 503, 504)
* HTTP 404 / 410 / 429

Failover **DOES NOT** trigger on:

* HTTP 401 / 403 (Authentication errors, to avoid rotating due to a banned account).

### Binding a provider to an independent playlist

A `provider://<name>` URL only resolves on an input that knows the profile `<name>`. An input learns it when its own
`url` or one of its alias `url` values starts with `provider://`.

If the playlist is fetched from a plain `http(s)://` URL (for example an independent playlist host) while the media
streams live on CDN hosts, a mapping can rewrite the channel URLs to `provider://cdn/...`. Without a binding, playback
fails before the master playlist with `Provider config for 'cdn' not found in input '<input>'` (HTTP 503).

Set `playback_provider` on the input to attach the profile without changing the playlist URL or the real accounts:

```yaml
provider:
  - name: cdn
    urls:
      - http://pl.example.com:4000
      - http://eu.example.com:4000
    provider_url_selection_policy: restart_from_first

inputs:
  - name: Provider
    type: m3u
    url: http://playlist.example.com/list.m3u?access_key=...
    playback_provider: cdn

sources:
  - inputs:
      - Provider
    targets:
      - name: cdn_target
        mapping:
          - cdn_mapping
        output:
          - type: m3u
```

The mapping rule lives in [`mapping.yml`](./mapping-dsl.md):

```yaml
mappings:
  mapping:
    - id: cdn_mapping
      mapper:
        - filter: Url ~ "^http://(pl|eu)[.]example[.]com:4000/"
          script: |
            parts = @Url ~ "^http://[^/]+/(?P<rest>.*)$"
            @Url = concat("provider://cdn/", parts.rest)
```

The field does not change playlist download, credentials, or connection limits. It makes `provider://<name>/...`
URLs resolvable and enables profile-aware failover and recovery across playback:

* **HLS entry resolution**: Mapped `provider://<profile>/...` media URLs retain their profile; unknown profiles fail
  closed. Plain HTTP URLs remain unchanged.
* **M3U catchup and archive**: Stream URLs maintain the `provider://` scheme and encoded query parameters through
  playback resolution.
* **Alias token lookup**: M3U alias accounts resolve upstream tokens from their own indexed streams rather than
  spending root account credentials.
* **Pinned session recovery**: Live HLS outage recovery cycles across alternative profile URLs within the active
  attempt without consuming duplicate retry budget.

Aliases inherit the binding.

## 2. Inputs (Data Sources) (`inputs`)

An `input` represents an upstream provider or a local media library.

```yaml
inputs:
  - name: my_provider
    type: xtream
    url: provider://my_failover_provider
    username: my_user
    password: my_password
    enabled: true
    sequential_group: 1
    cache_duration: 1d
    persist: playlist_{}.m3u
    playback_provider: my_failover_provider # optional, see below
    method: GET
    exp_date: "2028-11-30 12:34:12"
    headers: { }
    options: { }
    epg: { }
    aliases: [ ]
    panel_api: { }
```

### Input Base Parameters

| Parameter                 | Type   | Required | Default | Technical Impact & Background                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                |
| ------------------------- | ------ | -------- | ------- | -----------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------                  |
| `name`                    | String | Yes      |         | Internal reference ID for Tuliprox. Must be strictly unique. Critical for persistent UUID generation!                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                        |
| `type`                    | Enum   | No       | `m3u`   | Allowed: `m3u`, `xtream`, `stalker`, `library`, `music_library`, `staged`, `emby`, `jellyfin`, `silo`, `plex`, `music_radio` (see [Radio stations](radio.md)), [`plugin`](../plugins/events-notifications-inputs.md#input-providers), and `m3u_batch` / `xtream_batch` / `stalker_batch` (CSV offloading). Stalker inputs use the portal handshake/catalog flow instead of a plain playlist download.                                                                                                                                                                                                                        |
| `url`                     | String | Yes      |         | The Provider URL. Tuliprox supports magic scheme prefixes: `http(s)://`, `file://`, `batch://`, and **`provider://my_failover_provider`** (for the Failover System above).                                                                                                                                                                                                                                                                                                                                                                                                                                                   |
| `username` / `password`   | String | Often    |         | Mandatory for `xtream` and for Stalker inputs using `credentials_only` or `mac_plus_credentials`. Stalker inputs using `mac_only` do not need them. `emby`, `jellyfin` and `silo` inputs may use them instead of a token (login bootstrap).                                                                                                                                                                                                                                                                                                                                                                                  |
| `enabled`                 | Bool   | No       | `true`  | If `false`, this input is completely ignored in all processing, including all aliases. `account_disabled` (below) excludes only the root account: enabled aliases stay usable.                                                                                                                                                                                                                                                                                                                                                                                                                                               |
| `account_disabled`        | Bool   | No       | `false` | Excludes only the root account while enabled aliases keep serving. Tuliprox sets it automatically when the account is banned, disabled, or expired, and a panel renewal or a panel API credential update clears that automatic exclusion - unless `account_disabled_reason` is `manual`. Saving new root credentials in the source editor does not clear it.                                                                                                                                                                                                                                                                 |
| `account_disabled_reason` | Enum   | No       | `auto`  | Reason for the root exclusion: `auto` or `manual`. A missing value means `auto`. `manual` is set by the operator and is never cleared automatically; the expiry worker also never queries a manually excluded root. Use it to keep the root out of the pool while aliases serve, for example while the root credentials are used directly on a device. The reason is dropped when the account is enabled again. Saving the form with the account still excluded keeps an automatic exclusion automatic; to make it manual in the editor, lift the exclusion, save, then exclude the account again and save.                  |
| `sequential_group`        | Int    | No       |         | Optional non-zero process-wide group ID. Complete refreshes of inputs sharing an ID run one after another, including all Stalker page slices, in one update and across concurrent updates. Different groups and ungrouped inputs may overlap. Not valid for `staged` inputs; a staged overlay inherits its provider job.                                                                                                                                                                                                                                                                                                     |
| `cache_duration`          | String | No       | `0`     | **Crucial:** Determines how often Tuliprox actually downloads the raw list from the provider. At `1d` (1 day), Tuliprox serves from its local `.db` for 24 hours, even if you trigger hourly updates. This heavily protects against provider bans! Supported units are `s`, `m`, `h`, and `d`. If `cache_duration` is set, the cached provider playlist stored on disk is reused for subsequent updates instead of downloading it again.                                                                                                                                                                                     |
| `persist`                 | String | No       |         | Optional path template (e.g., `./playlist_{}.m3u`) to permanently store the downloaded raw provider list locally on your disk. The `{}` in the filename is filled with the current timestamp. For `m3u` use a full filename. For `xtream` use a prefix like `./playlist_`.                                                                                                                                                                                                                                                                                                                                                   |
| `playback_provider`       | String | No       |         | Name of a global `provider` profile bound to this input for `provider://` URLs created by a mapping. Only needed when input and alias `url` values are plain `http(s)://`; see [Binding a provider to an independent playlist](#binding-a-provider-to-an-independent-playlist). Startup fails for unknown names.                                                                                                                                                                                                                                                                                                             |
| `method`                  | Enum   | No       | `GET`   | HTTP Request method for playlist downloads (`GET` or `POST`).                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                |
| `exp_date`                | Mixed  | No       |         | Expiration date as `"YYYY-MM-DD HH:MM:SS"` or Unix timestamp. In server mode, Tuliprox refreshes missing or soon-expiring Xtream account dates through the account's `player_api.php` credentials; see [Automatic Xtream Expiration Refresh](#automatic-xtream-expiration-refresh).                                                                                                                                                                                                                                                                                                                                          |
| `headers`                 | Dict   | No       |         | Custom HTTP headers for the download (e.g., `User-Agent: My-Player`).                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                        |
| `epg`                     | Object | No       |         | Allows mapping of external XMLTV files (see [below](#input-subsections-object-keys)).                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                        |
| `aliases`                 | List   | No       |         | Connection pooling / Sub-accounts (see [below](#input-subsections-object-keys)).                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                             |
| `staged`                  | Object | No       |         | Staged overlay settings. Only valid when `type: staged` (see [below](#input-subsections-object-keys)).                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                       |
| `panel_api`               | Object | No       |         | Automated reseller account generation (see [below](#input-subsections-object-keys)).                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                         |
| `media_server`            | Object | Yes*     |         | Settings of `plex`, `emby`, `jellyfin` and `silo` inputs: library selection, credentials and catalog options. *Mandatory for these input types only; see [Media server inputs](#27-media-server-inputs-plex-emby-jellyfin-silo).                                                                                                                                                                                                                                                                                                                                                                                             |
| `clip_detection`          | Object | No       |         | Opt-in rules to reject clip answers on Live failover group members (see [below](#28-clip-detection-clip_detection)).                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                         |
| `directories`             | List   | No       |         | Scan directory names this input reads. Only valid for `library` and `music_library` inputs; empty means every enabled scan directory. Unknown names fail validation.                                                                                                                                                                                                                                                                                                                                                                                                                                                         |

#### Minimal Stalker Input Example

```yaml
inputs:
  - name: stalker_main
    type: stalker
    url: http://portal.example.com/c/
    stalker:
      auth_mode: mac_only
      mag_preset: generic_safe
      endpoint_preference: auto
      device:
        mac_address: '00:1A:79:12:34:56'
    enabled: true
```

Stalker refreshes write pages into an unpublished generation. Live, VOD, series, and EPG selected for one refresh
become active together only after the complete selection is durable. Until then, Tuliprox continues serving the
previous complete snapshot; a first import exposes no partial catalog. A saved checkpoint resumes after restart.

When `process_parallel` is enabled, progress messages include the input name. Targets wait for every enabled input in
their source and begin as soon as that source is ready, without waiting for unrelated sources.

Stalker playback is resolved on demand: the catalog is imported without materializing stream URLs, and a playback
request runs `create_link` against the portal when the item has no usable URL yet. A stale portal session is
re-handshaken once and the request is retried.

Stalker supports four authentication modes:

* `auto`: requires either a MAC address or a complete username/password pair.
* `mac_only`: requires `stalker.device.mac_address`; username/password are ignored.
* `credentials_only`: requires username and password; no MAC address is required.
* `mac_plus_credentials`: requires both a MAC address and username/password.

Some portals also check the identity of the box. Under `stalker.device` you can set `serial_number`, `device_id`,
`device_id2`, `signature` and `device_profile` (the model, such as `MAG254`). They are sent with `get_profile` as `sn`,
`device_id`, `device_id2`, `signature` and `stb_type`. If one of the first four is set without a model, the model of the
MAG preset is sent. Empty values are not sent, and tuliprox does not derive them from the MAC address: a portal can bind the
MAC address to the first device ID it sees. If a portal knows your box already, enter the values of that box.

An alias with a MAC address of its own is another box: it does not take `serial_number`, `device_id`, `device_id2` and
`signature` from its parent, so set them on the alias if the portal needs them. The device profile and all other values are
inherited. To an `http://` portal the values go in plain text, like the MAC address.

#### Input URL Schemes (`inputs[].url`)

Tuliprox utilizes a flexible URI-based system to define where input data originates.
Depending on the prefix used, the engine switches between remote downloads, local file access, or internal failover
logic.

| Scheme            | Target Type     | Technical Impact & Background                                                                                                                                                                                                                                                                                                 |
|:------------------|:----------------|:------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------|
| **`http(s)://`**  | Remote Server   | Standard method for downloading playlists from provider endpoints.                                                                                                                                                                                                                                                            |
| **`file://`**     | Local Storage   | Reads a playlist directly from the host filesystem. Useful for manual backups or pre-processed files.                                                                                                                                                                                                                         |
| **`provider://`** | Failover System | Resolves the URL via internal `provider` definitions. **Pro-Tip:** Use this to implement automatic rotation or failover between multiple mirrors/gateways of the same provider. New requests honor `provider_url_selection_policy`, so they can either resume from the last healthy URL or always restart from the first URL. |
| **`batch://`**    | CSV File        | Dedicated scheme for bulk alias management. Points to a local `;` separated CSV file (e.g., `batch://./aliases.csv`).                                                                                                                                                                                                         |

### Additional Notes

* **Automatic Type Conversion:** If the input `type` is set to `m3u` or `xtream` but the `url` starts with the
  `batch://` prefix,
  Tuliprox automatically upgrades the input to `m3u_batch` or `xtream_batch` respectively.
* **Outgoing Proxy Routing:** Per-input outgoing proxy and direct-connection routes are configured centrally under
  [`proxies:`](./config.md#named-outgoing-proxies-proxies) in `config.yml`.
* **Batch Constraints:** For `m3u_batch` and `xtream_batch`, only **local** CSV sources are permitted.
  You must use either the `batch://` scheme or a plain absolute/relative filesystem path.
* **Protocol Restrictions:** To ensure stability in batch processing, URI schemes such as `provider://`, `http(s)://`,
  or `file://` are strictly rejected when used within a batch context.

### Input Subsections (Object Keys)

| Block            | Description                                                                                 | Link                                                                       |
|:-----------------|:--------------------------------------------------------------------------------------------|:---------------------------------------------------------------------------|
| `headers`        | Custom HTTP request headers for playlist and EPG downloads.                                 | [See Headers](#21-headers-headers)                                         |
| `options`        | Behavior controls for metadata resolution, stream probing, and skip logic.                  | [See Options](#22-input-options-options)                                   |
| `epg`            | XMLTV source management and Smart Match fuzzy logic settings.                               | [See EPG](#23-epg-assignment--smart-match-epg)                             |
| `aliases`        | Connection pooling for multiple subscriptions from the same provider.                       | [See Aliases](#24-provider-aliases-aliases--batch)                         |
| `staged`         | Overlay settings for first-class staged inputs.                                             | [See Staged](#25-staged-sources-staged)                                    |
| `panel_api`      | Automated reseller panel integration (provisioning/renewal).                                | [See Panel API](#26-provider-panel-api-panel_api)                          |
| `media_server`   | Library selection, credentials and catalog options of Plex, Emby, Jellyfin and Silo inputs. | [See Media server inputs](#27-media-server-inputs-plex-emby-jellyfin-silo) |
| `clip_detection` | Opt-in rules to reject clip answers on Live failover group members.                         | [See Clip detection](#28-clip-detection-clip_detection)                    |

---

### 2.1 Headers (`headers`)

Allows the injection of custom HTTP headers into outgoing requests for this specific provider.
This is often required for providers that enforce `User-Agent` whitelisting or specific authorization tokens.

| Parameter       | Type   | Technical Impact & Background                                        |
|:----------------|:-------|:---------------------------------------------------------------------|
| `User-Agent`    | String | Mimics a specific player or browser to prevent 403 Forbidden errors. |
| `Authorization` | String | Manual token injection if required by the upstream API.              |
| `Referer`       | String | Can be used to bypass basic hotlink protections.                     |

```yaml
headers:
  User-Agent: "Mozilla/5.0 (Windows NT 10.0; Win64; x64) Tuliprox/3.0"
  X-Custom-Auth: "my-secret-token"
```

> **Note:** Some Flussonic providers select the catch-up format by `User-Agent`. With a VLC User-Agent (for example
> `VLC/3.0.21 LibVLC/3.0.21`), they return separate fMP4 video and audio renditions whose initialization objects
> (`.hls.fmp4`) fail with `403 Forbidden`, while the playlists still return `200`. The ffmpeg default User-Agent
> (`Lavf/…`) receives a combined MPEG-TS rendition that plays. If catch-up stops at the fMP4 initialization
> object, set a non-VLC `User-Agent` for this input. Then check that live and VOD playback still work, because
> some providers require a specific User-Agent.
>
> A per-channel `#EXTVLCOPT:http-user-agent` directive in the provider playlist overrides the input `User-Agent`
> on catch-up HLS requests. If a channel sets this directive to a VLC User-Agent, the input header has no effect
> for that channel. Change the directive to a non-VLC User-Agent as well, for example in a local copy of the
> playlist.

---

### 2.2 Input Options (`options`)

Controls the behavior during download and asynchronous metadata resolution (see the *Metadata Update* chapter) for this
specific provider.

| Parameter                                    | Type     | Default         | Technical Impact & Background                                                                                                                                                                                                                                                                                                  |
| :------------------------------------------- | :------- | :-------------- | :----------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `skip_live` / `skip_vod` / `skip_series`     | Bool     | `false`         | Immediately ignores entire categories during Xtream or Stalker ingestion. Saves massive amounts of RAM and runtime if you only want specific clusters from a provider.                                                                                                                                                         |
| `update_quality.live` / `.vod` / `.series`   | Int      | `0`             | Rejects an Xtream, Stalker, or parsed M3U cluster when its item count differs too much from the last accepted cluster. Values are percentages from `0` through `100`; `0` disables the guard.                                                                                                                                  |
| `xtream_live_stream_without_extension`       | Bool     | `false`         | Strips `.ts` from generated stream URLs.                                                                                                                                                                                                                                                                                       |
| `xtream_live_stream_use_prefix`              | Bool     | `true`          | Injects the `/live/` prefix into URLs.                                                                                                                                                                                                                                                                                         |
| `disable_hls_streaming`                      | Bool     | `false`         | Rewrites live `.m3u8` requests to `.ts` and bypasses Tuliprox HLS handling.                                                                                                                                                                                                                                                    |
| `flussonic_hls_catchup`                      | String   | `native`        | M3U Flussonic HLS catch-up mode: `native` or `bounded_archive`. See below.                                                                                                                                                                                                                                                     |
| `flussonic_hls_catchup_max_duration_secs`    | Int      | `14400`         | Maximum origin window in seconds for generated `bounded_archive` sources (1-604800). Longer player ranges are capped; explicit sources and native streams are unaffected.                                                                                                                                                      |
| `user_agent_stream_index`                    | Bool     | `false`         | Appends a process-local stream index to upstream `User-Agent` requests (e.g. `VLC/3.0 42`), keeping it stable for the session.                                                                                                                                                                                                 |
| `flussonic_hls_audio_tracks`                 | Bool     | `false`         | Labels fragmented-MP4 HLS objects below Flussonic `tracks-a<N>` paths as `audio/mp4` when the provider sends no specific `Content-Type`. Enable only for Flussonic sources.                                                                                                                                                    |
| `resolve_tmdb`                               | Bool     | `false`         | Enables TMDB queries for this specific input based on parsed titles to fill missing posters, release years and genres.                                                                                                                                                                                                         |
| `resolve_background`                         | Bool     | `true`          | Metadata scans run asynchronously in the background so the general playlist update (which blocks clients) finishes instantly.                                                                                                                                                                                                  |
| `resolve_series` / `resolve_vod`             | Bool     | `false`         | Fetches missing details like Plot or Cast via the Provider's API (`get_vod_info` / `get_series_info`).                                                                                                                                                                                                                         |
| `probe_series` / `probe_vod`                 | Bool     | `false`         | Allows explicit FFprobe analysis of movies or entire TV show seasons.                                                                                                                                                                                                                                                          |
| `probe_live`                                 | Bool     | `false`         | Allows FFprobe to periodically tap into Live-TV streams in the background.                                                                                                                                                                                                                                                     |
| `probe_live_interval_hours`                  | Int      | `120`           | Interval after which a Live stream is re-analyzed (Important as backup streams often change resolutions).                                                                                                                                                                                                                      |
| `resolve_delay` / `probe_delay`              | Int      | `2`             | **Ban Protection:** Hard wait time (in seconds) between API or Probe requests to the *same* provider! Prevents API spamming.                                                                                                                                                                                                   |
| `resolve_filter`                             | String   | -               | Filter expression to selectively resolve only entries matching the condition. Uses the same Filter syntax.                                                                                                                                                                                                                     |
| `probe_filter`                               | String   | -               | Filter expression to selectively probe only entries matching the condition. Uses the same Filter syntax.                                                                                                                                                                                                                       |
| `default_container_extension`                | String   | `mp4`           | Extension published when neither the provider nor the stream URL states one (default `mp4`). Applied at delivery, never stored; a configured value replaces the default but never overrides a provider value. Needed for Stalker VOD.                                                                                          |
| `container_extension_sampling`               | Object   | off             | Opt-in Stalker-only sampling of the portal's playback answer to learn VOD container extensions. See below.                                                                                                                                                                                                                     |
| `shared_burst_secs`                          | Int      | (global)        | Overrides [`reverse_proxy.stream.shared_burst_secs`](reverse-proxy.md#shared-live-streams) for shared live MPEG-TS streams this input delivers. `0` sends the whole burst buffer. A value in the [failover group settings](failover-groups-settings.md#shared_burst_secs) wins for group streams.                              |
| `pool_strategy`                              | String   | `round_robin`   | Account choice inside one priority group: `round_robin`, `least_connections` (lowest share of its limit in use; unlimited counts as idle), `earliest_expiry_first` (soonest `exp_date` first, accounts without one last). Priorities decide first in each pass; a cooling account yields to a free lower-priority account.     |
| `redirect_signing`                           | Object   | off             | Signs redirect URLs of this input for an operator origin or CDN. Aliases inherit the block. See below.                                                                                                                                                                                                                         |
| `alias_account_check`                        | Bool     | `false`         | Opts enabled, non-expired Xtream aliases into the `AliasAccountCheck` schedule task (see below).                                                                                                                                                                                                                               |
| `auto_lower_max_connections`                 | Bool     | `false`         | Clamps effective runtime connection limits downward when the provider reports a lower positive `max_connections` value (see below).                                                                                                                                                                                            |

For M3U inputs, `flussonic_hls_catchup: bounded_archive` generates a `catchup-source` for live entries with
`catchup="fs"`, no existing source, and a `/CHANNEL/mono.m3u8` URL. The generated URL uses
`/CHANNEL/archive-{utc}-{duration}.m3u8` and preserves the scheme, host, and query string, including tokens.
When the live entry is mapped to a playback provider and the generated template matches one of its URLs, archive
requests use that provider with its selection policy and failover; explicit sources keep their destination.
The live URL, explicit sources, other URL forms, and native TS entries remain unchanged. Archive requests use
a validated start and positive duration, capped to `flussonic_hls_catchup_max_duration_secs` (four hours by default).
Shorter requests retain their duration. The seven-day safety limit and HLS session identity use the capped range,
so selecting an older programme with `lutc` set to the current timestamp does not request the entire archive.
Changes to this option take effect after a playlist refresh. Missing archives are unavailable without a
fallback to live playback or moving timeshift playlists. Omit the option or set `native` to retain native behavior.

> **Note:** For `resolve_vod` and `resolve_series`, data is cached per input and only new or changed entries are
> updated.

#### Stalker container extension sampling

A Stalker portal names a movie's container only in its playback answer (`create_link`), so the playlist serves the
configured `default_container_extension` until something asks the portal. This opt-in block asks for the movies that
still have no extension and publishes what the portal answers.

```yaml
inputs:
  - name: stalker-portal
    type: stalker
    url: http://portal.example/stalker_portal/c/
    options:
      container_extension_sampling:
        enabled: true            # default false
        max_calls_per_update: 20 # default 20, maximum 200
        min_interval_secs: 3     # default 3, minimum 1
        stop_after_refusals: 2   # default 2, minimum 1
```

The run starts after a playlist update of that input, in the background, and never inside a client request. It:

* samples only movies whose provider value and URL state no extension and that have no sampled value yet,
* calls `create_link` through the input's Stalker account, never opening a media stream,
* makes at most `max_calls_per_update` calls, waits at least `min_interval_secs` between two calls, and stops the run
  after `stop_after_refusals` consecutive auth or rate refusals (401/403/429),
* does not run while the input is in maintenance or when its update failed, and never retries inside a run.

Learned values are stored in a per-input ledger file, `container_extension_ledger.json` beside the published Stalker
catalog, independent of the import, and are pruned when their items disappear from the catalog. Delivery order becomes:
provider value, URL extension, sampled value, configured `default_container_extension`, built-in `mp4`. Every published
token is canonical. Delete the ledger file to forget all sampled values; set `enabled: false` to stop sampling
altogether.

> **Note:** This is the only option that sends Stalker requests beyond the playlist import. Leave it off unless the
> provider tolerates the extra calls; the answers are also what makes `default_container_extension` unnecessary.

#### Signed redirects (`redirect_signing`)

When a viewer of this input plays in `redirect` proxy mode, Tuliprox answers with a `302` to the
provider URL. With `redirect_signing` set, Tuliprox signs that final URL first, so your own
origin or CDN can verify the request instead of trusting the provider credentials in the path.
Signing runs last, after failover selection and extension replacement, also for HLS and DASH
redirects. A signing failure answers `503` and never an unsigned URL. Reverse proxy playback is
not affected. EPG and info redirects of the input are signed as well, and logos when they lie on a
server of the input. A logo on another host, for example a public image server, is never signed, so
no other server sees a valid token.

Lists of a signed input never contain the raw provider URL, whatever `mask_redirect_url` says:
M3U lists link back to Tuliprox, Xtream lists publish no `direct_source`, and items of a signed
input stay out of the static M3U file, because a file has no viewer to sign for. The same goes for
STRM files of an output without `username`. Files written before signing was turned on keep their
content until the next playlist update. Turning signing on changes the delivered lists and their
tags, so players pick up the change on the next refresh.

```yaml
inputs:
  - name: my-provider
    type: xtream
    url: http://provider.example
    username: user
    password: pass
    options:
      redirect_signing:
        scheme: jwt            # jwt, secure_link or hmac_sha256; default jwt
        secret: "${env:TULIPROX_SIGNING_SECRET}"
        ttl_secs: 120          # default 120, clamped to 10 through 86400
        # token_param: token   # jwt only; default token
        # expires_param: expires
        # signature_param: md5 # secure_link default md5; hmac_sha256 default sig
        # template: "https://cdn.example/{stream_id}/{token}"  # optional URL template
        # aud: "tv"            # jwt only
        # iss: "tuliprox"      # jwt only
        # subject: opaque      # opaque (default) or username; jwt only
        # bind_client_ip: false
```

| Field               | Meaning                                                                                                                                                                                                                                                                      |
| :------------------ | :--------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `scheme`            | `jwt` signs an HS256 JSON Web Token. `secure_link` is compatible with the nginx `secure_link` module. `hmac_sha256` signs the request path and expiry with HMAC-SHA256.                                                                                                      |
| `secret`            | Required. An `${env:VAR}` reference or the path of a file that holds the secret. An unresolved reference or an unreadable file fails closed with `503`.                                                                                                                      |
| `ttl_secs`          | Lifetime of the token or signature in seconds. Values outside 10 to 86400 are clamped.                                                                                                                                                                                       |
| `token_param`       | Query parameter that carries the JWT. Default `token`.                                                                                                                                                                                                                       |
| `expires_param`     | Query parameter that carries the expiry (the HMAC schemes). Default `expires`.                                                                                                                                                                                               |
| `signature_param`   | Query parameter that carries the signature (the HMAC schemes). Defaults `md5` and `sig`.                                                                                                                                                                                     |
| `template`          | Optional URL template instead of query parameters. Placeholders: `{url}`, `{path}`, `{stream_id}`, `{stream}`, `{token}`, `{signature}`, `{expires}`, `{sub}`, `{remote_addr}`. For `jwt` the token placeholder is required, for the HMAC schemes the signature placeholder. |
| `aud`, `iss`        | Optional JWT claims. Only valid with the `jwt` scheme.                                                                                                                                                                                                                       |
| `subject`           | JWT `sub` claim: `opaque` (default) writes a stable 32 character hex HMAC-SHA256 of the user name keyed with the secret; `username` writes the plain user name.                                                                                                              |
| `bind_client_ip`    | Includes the trusted client IP in the signed material: the `ip` claim for `jwt`, the remote address for `secure_link`, a suffix of the signed string for `hmac_sha256`.                                                                                                      |

Without a template, the HMAC schemes place `expires` and the signature as query parameters.
The `secure_link` signature covers, in this order, the expiry, the request path, the client IP
(only with `bind_client_ip`) and the secret, MD5-hashed and base64url-encoded without padding,
which is the format the nginx module produces. The `hmac_sha256` signature covers the request
path and the expiry separated by `:`, plus `:` and the client IP when bound. Both sign the path of
the provider URL, also when a template puts the signature into the path. The client IP is the connection
address; `X-Real-IP` and `X-Forwarded-For` count only from a
[trusted proxy](./reverse-proxy.md#trusted-proxies-trusted_proxies). Stream previews of Stalker channels in the Web UI are signed without
a client IP. Existing query
parameters, IPv6 hosts and percent-encoding of the final URL stay intact; only a parameter with
the name of a signing parameter is replaced. The template applies to stream URLs only.

The secret is never logged and never returned unmasked by the API: a literal value travels
masked through the Web UI like the other secrets there. Prefer an environment reference or a
secret file. See the signed redirects recipe in the examples chapter for ready origin setups.

#### Update quality guard

`update_quality` protects Live, VOD, and Series clusters from unexpectedly small or large provider responses. It is
available for Xtream, expanded Xtream batch inputs, staged Xtream inputs, Stalker, expanded Stalker batch inputs, and
M3U inputs. For M3U, the downloaded document is partitioned by the parsed content cluster before the guard is evaluated;
accepted candidate clusters and retained previous clusters are combined before persistence.

```yaml
inputs:
  - name: guarded-provider
    type: xtream
    url: https://provider.example
    username: user
    password: password
    options:
      update_quality:
        live: 90
        vod: 90
        series: 100
```

Each value is a minimum percentage of similarity between the previous and candidate item counts:

* `0` disables the additional check and preserves the behavior of existing configurations.
* `90` accepts counts from 90% through 110% of the previous count, including both boundaries.
* `100` accepts only an identical item count.

On the **Playlist > Update** page, the input card shows the counts behind this guard as *Loaded from provider
before*, *Loaded from provider now* and *In use*. These are the entries of the input as the provider delivers them;
the filters, bouquets and mappings of a target do not change them, so excluding many groups of a target leaves these
figures unchanged. What a target published after its own processing is listed on the same page and detailed on the
Stats page.

With no previous cluster, the first non-empty candidate is accepted as the baseline; an empty candidate is not. A
rejected Xtream cluster retains its active cluster database and associated categories. A rejected Stalker cluster keeps
its previous active manifest entry and generation. Accepted clusters from the same update continue to publication, so
target processing receives newly accepted clusters together with retained clusters. The input remains usable and the
overall update is reported as partial. For Xtream, only the rejected cluster is marked for retry in the input cache;
Stalker continues to use its existing requested selection and refresh lifecycle.

#### Minimal Xtream MPEG-TS Example

```yaml
inputs:
  - name: ts-capable-provider
    type: xtream
    url: http://provider.example
    username: user
    password: pass
    options:
      disable_hls_streaming: true
```

#### Stable User-Agent Stream Index Example

```yaml
inputs:
  - name: indexed-provider
    type: xtream
    url: http://provider.example
    username: user
    password: pass
    headers:
      User-Agent: VLC/3.0
    options:
      user_agent_stream_index: true
```

The resulting upstream requests use a value such as `User-Agent: VLC/3.0 42`. The counter is global to the running
Tuliprox process and uses a 64-bit value to avoid reusing an index while an older session is still active. It starts
again when the process restarts. Shared playback uses the identity of the shared upstream session.

#### Provider account limits and alias check

Tuliprox records provider-reported `max_connections`, `active_cons`, `status`, and `exp_date` for Xtream inputs and
aliases whenever they are observed during playlist updates, reseller panel queries (`panel_api`), or scheduled alias
checks. These observations appear beside the configured values in the Web UI playlist inputs table and raise a
`provider.account.mismatch` notification once per change when the provider reports a different `max_connections` limit.
A provider status other than `Active` or `Trial`, and a failed alias check, are marked next to the account name.

* `auto_lower_max_connections` (default `false`): when enabled, clamps the effective runtime connection limit of the
  input and its aliases downward to `min(configured, provider)` whenever the provider reports a positive
  `max_connections` (`>= 1`). A configured `0` (unlimited) is clamped to the positive provider value. Limits are never
  raised above configuration, and `source.yml` and alias CSV files are never rewritten.
* `alias_account_check` (default `false`): opts enabled, non-expired Xtream aliases of this input into the
  [`AliasAccountCheck`](config.md#task-types) schedule task.

> **Warning:** Enabling `alias_account_check` sends an authentication login (`player_api.php`) to the provider. Too many
> logins can get an account banned. The option is off by default, and the scheduler performs at most **one** login per
> scheduled run and at most **one** login per account per **24 hours**. Failed checks never disable an alias
> automatically.

#### Stalker playback notes

* Stalker playlist preview in the Web UI now works through the same protected playlist endpoints used for other input types.
* Stalker items are imported with their portal metadata and playback descriptor but without a materialized stream URL, so the
  exported playlist never exposes the raw portal `cmd`.
* Playback resolves the item on demand: the reverse-proxy path runs `create_link` for the item's descriptor candidates and
  falls back to the item's stored `cmd` when no descriptor candidate is usable.
* Temp-link variants (`nginx_secure_link`, `flussonic_tmp_link`, `wowza_tmp_link`) are persisted as explicit playback modes
  and reused during runtime refresh, instead of being flattened into a generic direct-URL path.
* Runtime refresh reuses a cached Stalker client per input configuration and treats the session TTL as a soft re-handshake boundary.
  A portal that rejects the session (HTTP 401/403/204/456, or a `code` 44 / 440..449 body) triggers one re-handshake and retry;
  a portal that refuses the request again is reported with the portal's reason in the log.
* A playback request only ever reads the published catalog generation. If the input has no published catalog for the configured
  portal identity, playback fails with a log line naming that input instead of starting or discarding a refresh.
* Stalker EPG import also consumes the portal bulk-EPG endpoint during processing.
* The bulk-EPG path is streamed and batch-persisted to reduce peak memory pressure on large portals, but portal-specific
  tuning for pathological datasets is still a separate follow-up topic.
* Supported Stalker playback transports are currently `http` and `https` only. `rtmp://` / `rtsp://` commands are rejected
  explicitly because Tuliprox's reverse-proxy path does not relay those schemes.
* Fresh temp-link resolution is implemented. The still-open edge case is whether a specific portal also requires extra forwarded
  cookies or headers on the final media request after temp-link resolution.

---

### 2.3 EPG Assignment & Smart Match (`epg`)

Tuliprox can load external EPG sources and map them intelligently using advanced fuzzy matching to streams that are
missing a valid EPG ID.

The `epg.sources` list supports the following source types:

* **XMLTV** sources, which provide complete XMLTV channel and programme data.
* **ICS calendar** sources, which import iCalendar events and convert them into a virtual XMLTV-compatible EPG channel.
* [**Generated**](#generated-epg) sources, which build a guide from the channel names of event and 24/7 channels.

Tuliprox aggregates all configured EPG sources and assigns EPG data based on priority and matching rules.

In both the Xtream and M3U XMLTV guides, `/xmltv.php` lists all visible `<channel>` elements before the first
`<programme>`. The programmes follow the same channel order.

From each XMLTV `<programme>`, Tuliprox keeps `title`, the first `sub-title`, `desc`, `category` (with `lang`),
`icon`, every `episode-num` and the `live`, `new` and `previously-shown` flags. The `xmltv.php` output writes them
back under the same programme. `episode-num` elements keep their `system` attribute and text unchanged and in source
order (for example `xmltv_ns`, `onscreen` or `themoviedb.org`). Other programme elements are not passed through.

#### Show catalogue movie details in the Xtream guide

To show film details from a viewer's VOD edition across a target's Xtream guide, set `catalog_movie_metadata` to
`all` and refresh the target. Channels added on later refreshes are included without editing the setting.

```yaml
options:
  epg_output:
    catalog_movie_metadata: all
```

To enable it only for selected channels, keep using a list of published guide IDs, for example
`catalog_movie_metadata: [cine-plus-festival.test]`. A list containing `[all]` selects a channel whose ID is `all`.

In `/xmltv.php?output=xtream`, an airing with its own `themoviedb.org` reference to `movie/562299` might show
*La virgen de agosto* to a viewer who has that edition, and the guide's *Eva en août* to one who does not. When
several editions match, the first visible one in the target's VOD order wins. A distinct original title stored on
that edition is a second `<title>`. If no edition matches, or the selected edition has no usable title, the viewer
gets the broadcaster's entry, including its category labels and their `lang` attributes. Viewers who cannot see the
configured Live channel do not see its listings.

The guide uses the selected edition's synopsis and credits when available. It lists directors first, then one
`<actor>` per name in the edition's `cast`, in the stored order and without a `role` attribute. If `cast` is empty,
no actors are listed, even if the provider's separate `actors` field has names. Missing details are not filled from
another edition or from the broadcast listing.

`<date>` gives the film year shown in `get_vod_streams`, not the date of the airing. An edition with `year: 2019`
and `details.release_date: 2020-01-10` gets `<date>2019</date>`. Without a valid `year`, the guide uses only the
year from the stored release date. If neither supplies a year, the guide omits `<date>`. To change the year,
override `release_date` and republish the catalogue; use `release_date: null` to clear it. No EPG refresh is needed.

The programme uses the VOD listing's poster: `logo`, or `logo_small` if `logo` is empty. The `src` on `<icon>`
reappears as the text of `<image type="poster">` (XMLTV 1.4). If the edition has no usable poster, neither
appears. A broadcaster's entry keeps its icon without adding catalogue artwork.

At the end of the programme, the guide lists the poster first if present, then one `<image type="backdrop">` per
usable path in the edition's `video.details.backdrop_path`. Backdrops keep their catalogue order; blank and repeated
paths are skipped. A film can have backdrops without a poster. A poster alone never supplies a backdrop.
With resource rewriting enabled, the guide hides the source URLs of both kinds of artwork. When a player opens a
proxied HTTP image, Tuliprox checks that the edition is still visible. Only an image on the input's own origin
receives its configured headers; a redirect to another origin drops them. A stored Plex image links to the
movie's Xtream resource; Tuliprox contacts Plex only when the player opens the image.

If the edition has no genre, its only `<category>` is `Film`, even if the broadcaster calls it `Documental`.
An edition with `Drama` gets `Film`, then `Drama`. If its comma-separated `genre` lists `Documental` or `Documentary`,
the guide writes `Documentary` first, then `Film`. Other genres follow in catalogue order, one tag per label, without
blanks or duplicates. Catalogue categories have no `lang`. To correct a genre, change it at the source or set a
[playlist item override](playlist-overrides.md) and republish the catalogue. The EPG need not change.

A film with a VOD listing score of `7.6` gets `<star-rating><value>7.6/10</value></star-rating>`. With
[`metadata_update.imdb.replace_rating`](metadata-update.md#xtream-output) enabled, the guide uses the stored
effective score when the listing does. Changing the setting takes effect on the next request; the EPG need not be
republished. If the replacement is outside the ten-point scale or the listing prints it as zero, the guide omits
`<star-rating>` even if the edition has a stored five-point score. Without a replacement, a valid `rating_5based`
can supply the score (for example `3.75/5`) when the ten-point value is missing or unusable. An unrated edition
has no `<star-rating>`. The guide does not attribute the score to IMDb or use it as an age classification.

An edition with `details.mpaa_rating: PG-13` gets `<rating><value>PG-13</value></rating>` even if it has no star
score. The field can hold labels from different rating systems (Plex supplies its `contentRating` here), so the
guide leaves off the `system` attribute. If the label is missing or blank, the guide omits `<rating>`; it does not
infer a classification from `age` or `is_adult`.

Omitting the setting or specifying `[]` leaves it off. Neither `all` nor a list enables `vod_catchup`: a future airing
can show its film title without a replay marker. A metadata-only channel keeps its provider `catchup-id`. The option uses
published data without fetching movie details. On a mixed target, M3U playlists link explicitly to `output=m3u`
so their players still see the broadcaster's guide. The default for requests without a selector stays the same.

#### Use the VOD catalogue as an Xtream archive

A test channel can play a still image live and offer films from the same target for replay. Add its guide ID
and archive window (days) to the target in `source.yml`:

```yaml
sources:
  - inputs: [festival-live, movies]
    targets:
      - name: festival
        filter: 'Group ~ ".*"'
        output: [{ type: xtream }]
        options:
          epg_output:
            vod_catchup:
              cine-plus-festival.test: 7
```

`festival-live` is an ordinary live input: set its M3U `tvg-id` to `cine-plus-festival.test`, give it a playable live
URL, and set `epg.sources[].url` to the XMLTV file. `movies` can be a [local library](local-library.md) or an existing
VOD input. Use the published guide ID as the key. Empty IDs and IDs with surrounding whitespace are rejected.
With `lowercase_ids: true`, write ASCII letters in lowercase. With `adopt_guide_id_case: false`, a playlist ID of
`festival.mix` still matches a guide key of `Festival.Mix`; neither output changes spelling. In this mode, do not
configure two keys differing only in ASCII case: the playlist alias would be ambiguous.
Adding a live channel to the target's `favourites` does not require a second
`vod_catchup` entry: the favourite has its own stream ID and bouquet visibility but uses the same guide.

On a mixed target with VOD catch-up, `/xmltv.php` serves the Xtream guide by default, regardless of output order.
M3U downloads include `output=m3u` in `url-tvg` and `x-tvg-url` to keep the provider's `catchup-id` values. If you
enter the guide URL into an M3U player by hand, append `&output=m3u` to the URL with your credentials.
The `output` query parameter selects `m3u` or `xtream`. If the selected view has no published guide, the endpoint
returns an empty guide instead of switching views. On targets without VOD catch-up, a request with no selector
still uses the first published guide.

On a target refresh, `<episode-num system="themoviedb.org">movie/1356670</episode-num>` matches a movie whose
catalogue TMDB ID is `1356670`. No TMDB API call or title search is involved. A programme without a movie ID
does not inherit one from a film scheduled at the same time. If several editions match, replay uses the first in
playlist order whose input still supplies VOD and that passes the user's bouquet and content filter. Unmatched
programmes stay in the guide. `get_live_streams` advertises an archive when at least one airing is playable for the
user. If a refresh changes the listing while Tuliprox checks replay, it retries once. If the view changes again,
that response still lists the Live channels but advertises no archive on channels configured for VOD replay.
`get_simple_data_table` sets `has_archive: 1` only for ended, in-window airings when the user can access both the
live channel and its matched movie. If none are playable, the table starts at the current programme. The Xtream
XMLTV feed marks playable airings with `catchup-id` set to their start timestamp. Both `/timeshift/...` and `timeshift.php`
play the complete movie from its beginning. A channel configured for VOD replay does not fall back to the provider
archive if the local guide or replay is unavailable. For a failover group whose live playlist row cannot be read, a
request whose published guide ID is overridden to a `vod_catchup` ID still falls back to the provider archive when
the requested member (for a group or alias request: every member) does not carry that ID. Live playback is unchanged.

Use the table's `start_timestamp` or the XMLTV `catchup-id` for replay: both give the original start in Unix seconds
(UTC). The table's text `start` uses the user's EPG display time. A minute-only key prefers a programme starting in
that minute over one already in progress. Use the epoch if programmes start at different seconds in the same minute
or the clock repeats an hour. If the same start resolves to different visible editions, neither gets a replay marker.
`epg_request_timeshift` still adjusts provider requests, not local replays.

A live-only refresh can keep a previously published movie catalogue. If you remove a movie input from the target,
disable it, or set `skip_vod: true`, its films disappear from `get_vod_streams`. Categories with no remaining
visible movies disappear from `get_vod_categories` when the input is disabled or skipped, or when no movie input
remains. After you remove one of several movie inputs, unfiltered users still see the emptied categories until the
next refresh. A saved `/movie` URL for one of the removed films returns
`404`; the retained catalogue is not deleted. If every target input sets `skip_live: true`, the movies remain
available through VOD, but the live channel no longer offers replay.

Older versions without `vod_catchup` cannot decode any EPG rows written by this binary, even when `vod_catchup` was
never enabled or no movie link is present. When downgrading, remove `vod_catchup` from the configuration if set and
restore the pre-upgrade guides or refresh the targets with the older binary.

#### Example Configuration

The guides are defined once in `epg_sources`, and an input names the ones it uses:

```yaml
epg_sources:
  - name: provider_guide
    url: auto # The XMLTV address of the input below
    input: my_provider

  - name: local_1
    url: "http://localhost:3001/xmltv.php?epg_id=1"

  - name: formula_1
    type: ics
    url: "https://files-f1.motorsportcalendars.com/f1-calendar_p1_p2_p3_qualifying_sprint_gp.ics"
    channel_id: "f1.calendar"
    channel_title: "Formula 1"
    ics:
      timezone: "Europe/Budapest"
      event:
        title: "{summary}"
        description: "{description}"
        include_location: true
        include_categories: true
      dummy:
        enabled: true
        title: "No Formula 1 session"
        description: "There is currently no scheduled Formula 1 session."
        days_past: 1
        days_future: 30
        block_hours: 4
        min_gap_minutes: 1

inputs:
  - name: my_provider
    # ...
    epg:
      sources:
        - source: provider_guide
          priority: -2 # High priority
          logo_override: true # Replaces provider logos with EPG icons
        - source: local_1
          priority: -1
        - source: formula_1
          priority: -10
      smart_match:
        enabled: true
        fuzzy_matching: true
        match_threshold: 80
        best_match_threshold: 99
        name_prefix: { suffix: "." }
        name_prefix_separator: [":", "|", "-"]
        strip: ["3840p", "uhd", "fhd", "hd", "sd", "4k", "plus", "raw"]
        normalize_regex: '[^a-zA-Z0-9\-]'
```

#### EPG links of an input (`epg.sources`)

| Parameter           | Type   | Required | Default | Description                                                                                                                                  |
| :------------------ | :----- | :------: | :------ | :------------------------------------------------------------------------------------------------------------------------------------------- |
| **`source`**        | String |   Yes    |         | Name of an entry in [`epg_sources`](#named-epg-sources-epg_sources).                                                                         |
| **`priority`**      | Int    |    No    | `0`     | Determines the lookup order. **Lower numbers have higher priority.** `-2` is processed before `0`. Use negative numbers for primary sources. |
| **`logo_override`** | Bool   |    No    | `false` | If set to `true`, channel logos from the provider are replaced by icons found in the EPG source. This mainly applies to XMLTV sources.       |

#### Named EPG sources (`epg_sources`)

| Parameter            | Type   |    Required    | Description                                                                                                                                                                      |
| :------------------- | :----- | :------------: | :------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| **`name`**           | String |      Yes       | Unique name. Inputs refer to it, and the EPG status shows it instead of the host of the URL.                                                                                     |
| **`type`**           | Enum   |       No       | `xmltv` (default), `ics` or [`generated`](#generated-epg).                                                                                                                       |
| **`url`**            | String |   XMLTV, ICS   | URL or local path of the guide or `.ics` calendar. **`auto`** builds the XMLTV address from the account of `input`.                                                              |
| **`input`**          | String |     `auto`     | Name of the input whose account delivers the guide. Required with `url: auto` and refused with any other address.                                                                |
| **`cache_duration`** | String |       No       | How long a downloaded file is reused (`12h`, `2d`). Empty uses the value of the input that reads it. `0` downloads on every update, except a download from the last two minutes. |
| **`channel_id`**     | String |    ICS only    | Defines the generated XMLTV channel ID for the imported calendar. Playlist entries can reference this value through their EPG ID or receive it through Smart Match.              |
| **`channel_title`**  | String |       No       | Display name for the generated ICS EPG channel. If omitted, `channel_id` is used. This value is also a Smart Match candidate.                                                    |
| **`match_names`**    | List   |       No       | Additional names for matching the ICS channel to playlist entries, for example `F1`, `Formula One`, or `Formel 1`.                                                               |
| **`ics`**            | Object |       No       | Additional configuration for `type: ics`. See [ICS Calendar Source Parameters](#ics-calendar-source-parameters-ics).                                                             |
| **`generated`**      | Object | Generated only | Settings of a `type: generated` source. See [Generated EPG](#generated-epg).                                                                                                     |

Several inputs can use the same source, each with its own priority:

```yaml
epg_sources:
  - name: provider_a_guide
    url: auto
    input: provider_a
  - name: guide
    url: "https://example.org/xmltv.xml"
    cache_duration: 12h

inputs:
  - name: provider_a
    # ...
    epg:
      sources:
        - source: provider_a_guide
          priority: -2
        - source: guide
  - name: provider_b
    # ...
    epg:
      sources:
        - source: provider_a_guide # The guide of provider_a, loaded with the account of provider_a
        - source: guide
          priority: 5
          logo_override: true
```

* An `auto` guide always comes from the account of its `input`, whichever input uses it: same URL, user name, password,
  headers and proxy route. When the account changes, the address follows. While that input is in maintenance,
  disabled or expired, its provider is not contacted and the last stored guide is used.
* A link to a name that does not exist, a name that is used twice, an `input` that does not exist and a link with other
  settings of its own are configuration errors.
* Inputs that use the same source also share its download, see below.

In the Web UI every EPG source is an **EPG** block in the Source Editor. Connect it to an Xtream, M3U, Stalker or plugin
input to add the link, remove the connection to drop it. **Address from input** in its form is the same as `url: auto`
with `input`. Renaming a source or an input updates everything that refers to it. Deleting a source removes its links,
and an input cannot be deleted while an EPG source gets its address from it.

##### Sources defined inside an input

Older configurations define the guides directly in the input, with `url` and the other settings under `epg.sources`.
Tuliprox moves them at the first start: every guide becomes an entry in `epg_sources`, inputs with the same guide share
one entry, and each `auto` becomes an entry with its former input. Priorities, order, comments and `${env:...}`
references stay, and the old `source.yml` is kept in the backup directory. If the file has a layout that cannot be
changed in place, it is written new without its comments. A file with `${env:...}` in a number or a switch, for example
`max_connections: ${env:MAX}`, can not be moved. The start logs a warning, and the old form keeps working. A
guide whose whole address is one variable, for example `url: ${env:GUIDE}`, also stays in its input, because the
variable can mean `auto` or a real address.

With `auto_write_config_files: false` the file is not touched. The old form keeps working, and the Source Editor converts
it when you save there.

A scheduled refresh of the named guides is covered under [Schedules](./config.md#4-schedules-schedules)
(`type: EpgUpdate`).

#### Shared EPG downloads

Within one playlist update, Tuliprox downloads each EPG source only once when several inputs use the same URL, source
type, request method, headers and ICS size limit (for example one EPG service configured on many inputs). The other inputs get a
hard link of the downloaded file in their own cache directory, or a copy when a hard link is not possible. The input
or source `cache_duration` still applies first: an input with a fresh cached file does not download it again.

Playlist updates share EPG downloads too, parallel or not: a run reuses a download of the same EPG source that
another run finished in the last two minutes. Two manual updates started one after the other within two minutes get
the same file. An input or EPG source with `cache_duration: 0` can therefore get an EPG file that is up to two minutes old.

#### XMLTV Sources

XMLTV is the default source type, so `type: xmltv` can be left out.

`url: auto` generates the provider's native XMLTV endpoint from the URL, username, and password of the input named in
`input`. This works for Xtream inputs and for M3U inputs whose URL contains the credentials.

The ICS-only fields `channel_id`, `channel_title`, `match_names`, and `ics` are rejected on `type: xmltv` sources. This
keeps accidental calendar settings from changing XMLTV download or runtime behavior.

#### ICS Calendar Sources

ICS sources import iCalendar files and convert their `VEVENT` entries into XMLTV-compatible programme entries.
Recurring events using `RRULE`, `RDATE`, or `EXDATE` are detected but not expanded yet; Tuliprox imports the base
`DTSTART`/`DTEND` occurrence and logs one aggregated warning per parsed source when such entries are present.

An ICS source creates exactly one virtual EPG channel. It does **not** create a playlist channel or stream. The generated
`channel_id` must therefore be assigned to an existing playlist entry by one of the following mechanisms:

* the playlist entry already uses the same EPG ID,
* a mapper rule assigns the EPG ID,
* Smart Match matches the playlist channel name against `channel_id`, `channel_title`, or `match_names`.

The generated programmes are written into the regular XMLTV output. M3U and Xtream use the same internal
`epg_channel_id` assignment, so the same `channel_id` works for both input types. If an Xtream provider supplies a valid
but unwanted EPG ID, use a mapping rule to overwrite the stream's EPG ID with the ICS `channel_id`.

Example using the public Formula 1 calendar:

```yaml
epg_sources:
  - name: formula_1
    type: ics
    url: "https://files-f1.motorsportcalendars.com/f1-calendar_p1_p2_p3_qualifying_sprint_gp.ics"
    channel_id: "f1.calendar"
    channel_title: "Formula 1"
    match_names:
      - "F1"
      - "Formula One"
      - "Formel 1"
    ics:
      timezone: "Europe/Budapest"
      event:
        title: "{summary}"
        description: "{description}"
        include_location: true
        include_categories: true
      dummy:
        enabled: true
        title: "No Formula 1 session"
        description: "There is currently no scheduled Formula 1 session."
        days_past: 1
        days_future: 30
        block_hours: 4
        min_gap_minutes: 1

inputs:
  - name: my_provider
    # ...
    epg:
      sources:
        - source: formula_1
```

A playlist channel can then be linked explicitly by using the generated EPG channel ID:

```m3u
#EXTINF:-1 tvg-id="f1.calendar" tvg-name="Formula 1",Formula 1
http://example.org/live/f1/index.m3u8
```

Alternatively, Smart Match can match playlist names such as `Formula 1`, `F1`, or `Formel 1` when the corresponding
values are configured through `channel_title` or `match_names`.

#### ICS Calendar Source Parameters (`ics`)

| Parameter                    | Type   | Required | Default    | Technical Impact & Background                                                                                                                                    |
| :--------------------------- | :----- | :------: | :--------- | :--------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| **`timezone`**               | String |    No    | `UTC`      | Fallback timezone for floating ICS timestamps and the local dummy block calculation. Use an IANA zone such as `Europe/Budapest`, `UTC`, or `America/New_York`.   |
| **`event`**                  | Object |    No    |            | Controls how calendar events are mapped to programme title and description. See [ICS Event Mapping](#ics-event-mapping-event).                                   |
| **`dummy`**                  | Object |    No    |            | Controls optional gap filling with generated dummy programme entries. See [ICS Dummy Gap Filling](#ics-dummy-gap-filling-dummy).                                 |
| **`include_cancelled`**      | Bool   |    No    | `false`    | If set to `true`, calendar events with `STATUS:CANCELLED` are imported. By default, cancelled events are skipped.                                                |
| **`max_events`**             | Int    |    No    | `50000`    | Safety budget for encountered `VEVENT` blocks, including invalid or skipped events. Parsing stops when the budget is exhausted. Hard cap: `200000`.              |
| **`max_download_bytes`**     | Int    |    No    | `10485760` | Maximum downloaded ICS size in bytes. The default is 10 MiB. Hard cap: `52428800` (50 MiB).                                                                      |
| **`max_decompressed_bytes`** | Int    |    No    | `20971520` | Maximum decompressed ICS size in bytes. The default is 20 MiB. Hard cap: `104857600` (100 MiB).                                                                  |

`timezone` must be a valid IANA timezone known to Tuliprox, for example `UTC`, `Europe/Budapest`, or
`America/New_York`.

#### ICS Event Mapping (`event`)

The `event` block controls how ICS `VEVENT` properties are converted into EPG programme fields.

```yaml
ics:
  event:
    title: "{summary}"
    description: "{description}"
    include_location: true
    include_categories: true
```

| Parameter                | Type   | Required | Default         | Technical Impact & Background                                                           |
| :----------------------- | :----- | :------: | :-------------- | :-------------------------------------------------------------------------------------- |
| **`title`**              | String |    No    | `{summary}`     | Template used for the generated programme title.                                        |
| **`description`**        | String |    No    | `{description}` | Template used for the generated programme description.                                  |
| **`include_location`**   | Bool   |    No    | `false`         | Appends the ICS `LOCATION` value to the generated programme description when available. |
| **`include_categories`** | Bool   |    No    | `false`         | Appends ICS `CATEGORIES` to the generated programme description when available.         |

Supported template variables:

| Variable            | Description                                       |
| :------------------ | :------------------------------------------------ |
| **`{summary}`**     | The ICS `SUMMARY` value. Usually the event title. |
| **`{description}`** | The ICS `DESCRIPTION` value.                      |
| **`{location}`**    | The ICS `LOCATION` value.                         |
| **`{categories}`**  | The ICS `CATEGORIES` value.                       |
| **`{uid}`**         | The ICS `UID` value.                              |
| **`{start}`**       | The localized event start time.                   |
| **`{end}`**         | The localized event end time.                     |

Example:

```yaml
ics:
  event:
    title: "Formula 1: {summary}"
    description: "{description}"
    include_location: true
    include_categories: true
```

#### ICS Time Handling

Tuliprox converts all imported calendar events into the internal EPG time format.

Supported ICS time forms:

| ICS Time Form                                  | Behavior                                                                 |
| :--------------------------------------------- | :----------------------------------------------------------------------- |
| `DTSTART:20260306T123000Z`                     | Treated as UTC.                                                          |
| `DTSTART;TZID=Europe/Berlin:20260306T1230`     | Interpreted in the specified `TZID` timezone and converted internally.   |
| `DTSTART:20260306T123000`                      | Treated as a floating timestamp and interpreted using `ics.timezone`.    |
| `DTSTART;VALUE=DATE:20260306`                  | All-day events. These are ignored.                                       |

For regular programme entries, an ICS event must provide a valid start and end time. `DTEND` is preferred. If `DTEND`
is missing, Tuliprox may use `DURATION` when present. Events without a usable end time are skipped. For template
variables, `{start}` and `{end}` are formatted consistently; when `DURATION` supplies the end time, `{end}` uses the
same display timezone as `DTSTART`.

#### ICS Dummy Gap Filling (`dummy`)

ICS calendars often only contain real events, for example race sessions, meetings, or special broadcasts. This may leave
large gaps in the EPG. The optional dummy gap filler can create placeholder programmes for these gaps.

Dummy entries are generated in local day blocks. By default, the block size is 4 hours:

```text
00:00 - 04:00
04:00 - 08:00
08:00 - 12:00
12:00 - 16:00
16:00 - 20:00
20:00 - 24:00
```

Example:

```yaml
ics:
  timezone: "UTC"
  dummy:
    enabled: true
    title: "No Formula 1 session"
    description: "There is currently no scheduled Formula 1 session."
    days_past: 1
    days_future: 30
    block_hours: 4
    min_gap_minutes: 1
```

| Parameter             | Type   | Required | Default              | Technical Impact & Background                                                                                                                                      |
| :-------------------- | :----- | :------: | :------------------- | :----------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| **`enabled`**         | Bool   |    No    | `false`              | Enables generation of dummy programme entries for gaps without real events.                                                                                        |
| **`title`**           | String |    No    | `No programme entry` | Programme title for generated dummy entries.                                                                                                                       |
| **`description`**     | String |    No    | empty                | Programme description for generated dummy entries.                                                                                                                 |
| **`days_past`**       | Int    |    No    | `1`                  | Number of days before the current day for which dummy entries are generated.                                                                                       |
| **`days_future`**     | Int    |    No    | `14`                 | Number of days after the current day for which dummy entries are generated.                                                                                        |
| **`block_hours`**     | Int    |    No    | `4`                  | Size of the local dummy blocks in hours. The value must divide 24 evenly. For example: `1`, `2`, `3`, `4`, `6`, `8`, or `12`.                                      |
| **`min_gap_minutes`** | Int    |    No    | `1`                  | Minimum gap length required to generate a dummy entry. Smaller gaps are ignored to avoid tiny placeholder programmes caused by second-level timestamp differences. |

Dummy entries never replace real programme entries. They only fill uncovered time ranges.

`days_past` is capped at `30`; `days_future` is capped at `366`. Dummy titles use the same length cap as event summaries
and dummy descriptions use the same length cap as event descriptions.

Example with one real event from `03:30` to `05:00`:

```text
00:00 - 03:30  No Formula 1 session
03:30 - 05:00  Real calendar event
05:00 - 08:00  No Formula 1 session
08:00 - 12:00  No Formula 1 session
...
```

Example with an event aligned to a block boundary:

```text
00:00 - 04:00  No Formula 1 session
04:00 - 06:00  Real calendar event
06:00 - 08:00  No Formula 1 session
08:00 - 12:00  No Formula 1 session
...
```

If two events are adjacent, no dummy programme is inserted between them:

```text
10:00 - 11:00  Real calendar event
11:00 - 12:00  Real calendar event
12:00 - 16:00  No Formula 1 session
```

Dummy block boundaries are calculated in `ics.timezone`. Around daylight saving time changes, the local block labels
remain stable, for example `00:00 - 04:00`, `04:00 - 08:00`, and so on, while the corresponding UTC duration may differ.
If a local boundary does not exist during a spring-forward transition, it maps to the first real instant after the gap.
If a boundary is ambiguous during a fall-back transition, the earlier occurrence is used. Any resulting zero-length or
negative UTC interval is omitted, so generated dummy programmes remain ordered, non-overlapping, and continuous over
the real local day.

#### ICS Download and Security Notes

ICS sources use the same download infrastructure as playlist and XMLTV EPG downloads. This means that input-level
headers, disabled headers, default user-agent handling, cache handling, retry behavior, provider failover, and sanitized
error logging are applied consistently.

Supported URL forms for ICS sources:

| URL Form         | Description                                                               |
| :--------------- | :------------------------------------------------------------------------ |
| `https://...`    | Recommended for remote calendar files.                                    |
| `http://...`     | Supported when explicitly needed.                                         |
| `webcal://...`   | Normalized internally to `https://...`.                                   |
| `provider://...` | Uses a configured Tuliprox provider failover definition.                  |
| `file://...`     | Reads a local calendar file from the host filesystem.                     |
| local path       | Reads a local relative or absolute file path, subject to path validation. |

Unsupported or unsafe schemes such as `data:`, `ftp:`, `gopher:`, `javascript:`, `mailto:`, or `ssh:` are rejected.

Tuliprox does not load external resources referenced inside the ICS file. Fields such as `ATTACH`, `URL`, `ORGANIZER`,
`ATTENDEE`, or `IMAGE` are treated as metadata only and must not trigger additional network requests.

To protect the server, ICS imports are bounded by safety limits such as maximum download size and maximum event count.
Sensitive request data, such as credentials and authorization headers, is sanitized in logs and error messages.

Additional parser limits are enforced regardless of the configured values:

| Limit | Hard Cap |
| :---- | :------- |
| Physical or unfolded ICS line length | 128 KiB |
| Properties per `VEVENT` | 256 |
| Imported `SUMMARY` text | 4 KiB, truncated at a UTF-8 boundary |
| Imported `DESCRIPTION` text | 64 KiB, truncated at a UTF-8 boundary |

If the file itself is unreadable, too large, not valid UTF-8, violates the line-length limit, or does not contain one
complete, correctly nested `VCALENDAR` envelope, the source fails. A correctly wrapped calendar without events is
valid. If a single `VEVENT` inside that envelope is malformed, has too many properties, has an unknown event `TZID`, or
lacks a usable
`DTSTART`/`DTEND`/`DURATION`, that event is skipped and the remaining events continue to be imported. The Web UI EPG
preview uses the same merged output behavior as the client XMLTV output, including ICS dummy gap filling. If a cached
`.ics` file cannot be parsed in preview, Tuliprox ignores the cached file and downloads the source again through the
normal EPG download path.

The graphical source editor currently preserves existing ICS fields when editing an input, but full creation and editing
of every ICS-specific field is YAML-first. Configure new ICS sources in `source.yml`.

#### Smart Match Parameters (`smart_match`)

The fuzzy matching logic attempts to "guess" the EPG ID by generating search keys based on the channel name.

For XMLTV sources, Tuliprox uses the channel IDs, the display names and the channel numbers (`<lcn>`) from the XMLTV
file.

For ICS sources, Tuliprox uses the generated virtual channel metadata:

* `channel_id`
* `channel_title`
* `match_names`

| Parameter               | Type   | Default            | Technical Impact                                                                                                     |
| :---------------------- | :----- | :----------------- | :------------------------------------------------------------------------------------------------------------------- |
| `enabled`               | Bool   | `false`            | Activates the Smart Match engine for streams without a fixed `tvg-id`.                                               |
| `fuzzy_matching`        | Bool   | `false`            | Fallback to phonetic and Jaro-Winkler similarity matching if exact ID match fails.                                   |
| `match_threshold`       | Int    | `80`               | Minimum similarity score (10-100) required to accept a fuzzy match.                                                  |
| `best_match_threshold`  | Int    | `95`               | Minimum score for the strict fallback used when phonetic keys differ.                                                |
| `name_prefix`           | Object | `ignore`           | Options: `ignore`, `suffix`, `prefix`. For `suffix`/`prefix`, a concat string (e.g., `{ suffix: "." }`) is required. |
| `name_prefix_separator` | List   | `[':', '\|', '-']` | Characters used by providers to delimit country codes (e.g., `US:`, `FR\|`).                                         |
| `strip`                 | List   | *(quality tags)*   | Resolution, codec and frame-rate markers stripped as complete terms before matching.                                 |
| `normalize_regex`       | String | `[^a-zA-Z0-9._\-]` | Default pattern preserving the separators commonly found in XMLTV channel IDs.                                       |

When upgrading, an explicitly configured legacy pattern such as `[^a-zA-Z0-9\-]` remains unchanged and continues to
remove periods and underscores. Remove that override or set `[^a-zA-Z0-9._\-]` to adopt the new default behavior.

#### How Smart-Matching works

If a stream is missing the `tvg-id`, Tuliprox performs the following steps:

1. **Normalization:** The channel name (e.g., `US: HBO HD 4K`) is processed.
2. **Prefix Extraction:** Using `name_prefix_separator`, Tuliprox identifies `:` and splits the name. It recognizes `US`
   as the country prefix.
3. **Cleaning:** It strips terms defined in `strip` ("4K", "HD") and applies the `normalize_regex`. The core name
   becomes `hbo`.
4. **Reconstruction:** Using `name_prefix.suffix` (`.`), the country code is appended to the name. The target search key
   becomes `hbo.us`.
5. **Channel Number:** A guide channel that publishes `<lcn>` is offered to the playlist channels that state the same
   number, which is how sub-channels such as `5.1`, `5.2` and `5.3` are told apart even when they share a display name.
   The number is read from the tuner stream URL (`.../auto/v5.2`), the form the `HDHomeRun` HTTP API publishes. It is
   deliberately not read from a title (`5 USA` is not channel 5) or from `chno` (the numbering stage overwrites it with
   the output position), and it never passes through `normalize_regex`: a pattern without a dot would turn `5.2` into
   `52`. An exact name match and a valid existing `tvg-id` still take precedence, but the number outranks a fuzzy name
   guess — sub-channels share the call sign of their main station, which is exactly where fuzzy matching fails.
6. **Exact Matching:** Normalized XMLTV IDs and display names are checked first. Source priority resolves duplicate
   exact candidates. Quality variants sharing one normalized name can reuse a populated direct ID.
7. **Fuzzy Matching:** When enabled, the engine scores every candidate in the matching **Double Metaphone** bucket and
   keeps the globally best result rather than the first acceptable result. If the phonetic lookup yields nothing, a
   same-initial fallback is allowed only at `best_match_threshold`.
8. **Safety Checks:** Numeric signatures must agree (`TF1` cannot match `TF1+1`), tied candidates are rejected, and
   low-confidence candidates must beat the runner-up by a minimum margin. Explicit XMLTV ID country suffixes prevent
   cross-country matches, and decorative playlist separators are ignored.
9. **Programme Validation:** A channel declaration without programmes is not treated as a successful guide match.
   Tuliprox keeps ranked alternatives while parsing and selects the best candidate that actually contributes programme
   data. Existing IDs with no programmes can therefore be replaced by a populated, semantically compatible candidate.
   ICS channels with an enabled dummy policy also count as populated.

At `debug` level, each processed input emits one `Smart EPG summary` with the number of live channels whose original ID
was valid, whose ID was assigned by Smart Match, or which remained unresolved. Inputs that publish channel numbers add
a `Smart EPG channel numbers` line with how many resolved that way and how many were claimed by more than one guide
channel.

A channel number that two guide channels claim resolves to neither, exactly as with an ambiguous name: no EPG is
preferred over another channel's EPG.

For an ICS source, the generated EPG channel participates in the same matching process. For example, this configuration:

```yaml
epg_sources:
  - name: formula_1
    type: ics
    url: "https://files-f1.motorsportcalendars.com/f1-calendar_p1_p2_p3_qualifying_sprint_gp.ics"
    channel_id: "f1.calendar"
    channel_title: "Formula 1"
    match_names:
      - "F1"
      - "Formel 1"

inputs:
  - name: my_provider
    # ...
    epg:
      sources:
        - source: formula_1
```

can match playlist channel names such as:

```text
Formula 1
F1
Formel 1
```

> **Note:** Lower `match_threshold` values increase the chance of EPG assignment but may lead to incorrect matches for
> channels with very similar names.

#### Generated EPG

Event and 24/7 channels usually have no guide. The information is often part of the channel name, for example
`NFL 01: Bills vs Jets 20:00 ET`. An `epg_sources` entry with `type: generated` builds a guide from these names. It
downloads nothing. A filter selects the channels, and an ordered list of strategies decides what they get. The first
strategy that yields programmes wins. Only live channels of targets with an EPG capable output get a generated guide.

| Strategy       | Applies to                    | Result                                                              |
| :------------- | :---------------------------- | :------------------------------------------------------------------ |
| `channel_name` | channels without a real guide | Blocks of some hours over all days, titled from the channel name.   |
| `name_pattern` | channels without a real guide | One event at the time found in the name, optional filler around it. |
| `gap_fill`     | channels with a real guide    | Filler in the holes of the real guide.                              |

A generated source can only be defined in `epg_sources`. Inputs link it with `source`, and `priority` orders several
generated sources (the first one that matches a channel wins). `generated:` written directly into an input is refused,
as are `url`, `input`, `cache_duration` and the calendar fields on a generated source. `logo_override` on the link has
no effect. In the Web UI the source is an **EPG** block of type **Generated** in the Source Editor.

##### Event channels

Each channel name carries the time of one event. The trailing `channel_name` strategy catches the names without a
time, so that an event slot keeps its guide entry on days without an event.

```yaml
epg_sources:
  - name: sport_events
    type: generated
    generated:
      filter: 'Group ~ "(?i)^(NFL|NBA|PPV)"'
      timezone: America/New_York
      days_past: 1
      days_future: 3
      strategies:
        - type: name_pattern
          field: caption
          # NFL 01: Bills vs Jets 20:00 ET
          pattern: '^\w+ \d+: (?<title>.+?) (?<start>\d{1,2}:\d{2}) (?<tz>[A-Z]{2,4})$'
          time_format: "%H:%M"
          duration_minutes: 180
          title: "{title}"
          upcoming_title: "Upcoming: {title} at {time}"
          ended_title: "Ended: {title}"
        - type: channel_name
          title: "{name}"
          block_hours: 4

inputs:
  - name: my_provider
    # ...
    epg:
      sources:
        - source: sport_events
```

##### 24/7 channels and holes in a real guide

`gap_fill` completes channels that have a real guide, `channel_name` covers the 24/7 channels that have none.

```yaml
epg_sources:
  - name: provider_guide
    url: auto
    input: my_provider
  - name: always_on
    type: generated
    generated:
      filter: 'Group ~ "(?i)24/7" OR Input = "my_provider"'
      strategies:
        - type: gap_fill
          title: "No programme entry"
        - type: channel_name
          pattern: '^24/7[ :|-]+(?<title>.+)$'
          title: "{title}"
          block_hours: 1

inputs:
  - name: my_provider
    # ...
    epg:
      sources:
        - source: provider_guide
        - source: always_on
```

##### Source settings (`generated`)

| Key            | Default | Limit / note                                                                           |
| :------------- | :------ | :------------------------------------------------------------------------------------- |
| `filter`       | none    | Required. Filter language of the targets, templates allowed, `plugin.*` calls refused. |
| `timezone`     | `UTC`   | IANA name. Sets the day and block boundaries and is the default for parsed times.      |
| `days_past`    | `1`     | `0` to `7`.                                                                            |
| `days_future`  | `3`     | `0` to `14`.                                                                           |
| `max_channels` | `2000`  | `1` to `10000`, counted per source and target.                                         |
| `override`     | `false` | `channel_name` and `name_pattern` also apply to channels with a real guide.            |
| `strategies`   | none    | Required, `1` to `16` entries, each selected by `type`. Unknown keys are refused.      |

##### Strategy `channel_name`

| Key           | Default   | Limit / note                                                                             |
| :------------ | :-------- | :--------------------------------------------------------------------------------------- |
| `field`       | `caption` | Name to read: `caption` (title, else name), `name` or `title`.                           |
| `pattern`     | none      | Regular expression, at most 1 KiB. A name that does not match goes to the next strategy. |
| `title`       | `{name}`  | Template, at most 4 KiB. Placeholders: `{name}` and the named groups of `pattern`.       |
| `description` | none      | Template like `title`.                                                                   |
| `block_hours` | `1`       | Must divide 24: `1`, `2`, `3`, `4`, `6`, `8`, `12` or `24`.                              |

##### Strategy `name_pattern`

| Key                  | Default   | Limit / note                                                                         |
| :------------------- | :-------- | :----------------------------------------------------------------------------------- |
| `field`              | `caption` | As for `channel_name`.                                                               |
| `pattern`            | none      | Required, at most 1 KiB, needs the named group `start`.                              |
| `time_format`        | `%H:%M`   | `chrono` strftime format of the groups `start` and `end`.                            |
| `date_format`        | none      | Format of the group `date`. Required if the pattern has that group.                  |
| `timezone`           | source    | IANA name for names without a `tz` group.                                            |
| `tz_aliases`         | none      | Map of abbreviation to IANA name. Wins over the built-in list, case does not matter. |
| `duration_minutes`   | `180`     | `1` to `1440`. Used when there is no `end` group.                                    |
| `title`              | see note  | `{title}` if the pattern has a group `title`, else `{name}`.                         |
| `description`        | none      | Template for the event.                                                              |
| `upcoming_title`     | none      | Title of the filler before the event. Without it there is no filler before.          |
| `ended_title`        | none      | Title of the filler after the event. Without it there is no filler after.            |
| `filler_block_hours` | `4`       | Block size of the filler, must divide 24.                                            |

The groups `title`, `start`, `end`, `date` and `tz` have a meaning, every other named group is free for templates.
Templates take `{name}` (the name the strategy reads), the named groups and `{time}`, the event start as `HH:MM` in
the timezone of the event. `{time}` exists only in `name_pattern`. An unknown placeholder is a configuration error,
as are an invalid expression, time format or timezone.

##### Strategy `gap_fill`

| Key               | Default              | Limit / note                                                             |
| :---------------- | :------------------- | :----------------------------------------------------------------------- |
| `title`           | `No programme entry` | Template, at most 4 KiB. The only placeholder is `{name}` (the caption). |
| `description`     | empty                | Template like `title`.                                                   |
| `block_hours`     | `4`                  | Must divide 24.                                                          |
| `min_gap_minutes` | `1`                  | Shorter holes stay empty.                                                |

##### Time rules

* **Window:** local midnight `days_past` days ago to local midnight after `days_future` days ahead, in the source
  `timezone`.
* **Timezone of an event:** the group `tz`, else the strategy `timezone`, else the source `timezone`.
* **Abbreviations in `tz`:** first `tz_aliases`, then the built-in list, then an IANA name. Built in are
  `ET`/`EST`/`EDT` (New York), `CT`/`CST`/`CDT` (Chicago), `MT`/`MST`/`MDT` (Denver), `PT`/`PST`/`PDT`
  (Los Angeles), `UK`/`BST` (London), `GMT`/`UTC`, `CET`/`CEST` (Berlin) and `EET`/`EEST` (Athens). They name zones,
  not fixed offsets, so `EST` also works in summer. An unknown abbreviation makes the strategy miss, a time is never
  guessed.
* **A time without minutes** such as `8PM` (`time_format: "%I%p"`) is a full hour.
* **A name without a date:** the event is the occurrence of the time within 24 hours that is still recent. A started
  event stays for its `duration_minutes`, at least 6 and at most 23 hours, then the next day's occurrence is shown.
  With the default duration, at 23:30 a 20:00 event is today, a 00:30 event is tomorrow, and at 00:30 a 23:00 event
  is yesterday's.
* **A date without a year** is read as last, this or next year, whichever is closest to now.
* **`end` not after `start`** means the next day.
* **An impossible date or time** (`2/31`, `25:99`) does not match.
* **Daylight saving time:** an ambiguous local time takes the earlier instant, a skipped one the next existing minute.
* **Filler** covers the window before and after the event, the event itself is never cut. An event outside the window
  shows only the filler. Without the matching filler title the strategy misses and the next one is tried.

A name without a date is read again on every update, so a name that the provider never changes shows the same event
again the next day. The guide also only moves forward when it is rebuilt. Schedule at least one update a day (see
[Schedules](./config.md#4-schedules-schedules)).

##### Precedence

A real guide is the programmes of the XMLTV, ICS, plugin or managed sources of the channel's **own input** that are
current or upcoming within the window. A guide that only covers the past, and a guide channel without programmes,
count as absent.

* With a real guide only `gap_fill` applies, and it never replaces a programme.
* With `override: true`, `channel_name` and `name_pattern` also apply over a real guide. The channel then gets its own
  generated id, so other channels that share the real id keep the real guide.
* Smart Match can attach a real guide to an event slot by name. The real guide wins. Use `override: true` or a narrower
  [`smart_match`](#23-epg-assignment--smart-match-epg).
* A channel that no strategy matches stays unchanged.

##### Guide ids

A channel without a real guide gets the id `tp-gen.` plus 16 hex characters. The id comes from the identity of the
channel and the stream file of its URL, never from its name, so it survives renamed event slots, a new password and a
new host. It replaces a provider `tvg-id` that has no guide anyway. M3U output carries it as `tvg-id`, Xtream lists as
`epg_channel_id`.

An EPG id set by a per-item override is kept: the generated programmes are stored under that id, and real programmes
under it still win. An override that clears the EPG id means no guide for that channel.

Renames and mappings that run before the EPG step are visible to the `filter` and the `pattern`. `after_epg` mappings
are not, so they can clean up a channel name without hiding the time from the guide.

For a channel with a generated guide, `get_short_epg` answers from the local guide and no longer falls back to the
short EPG of the provider.

##### Limits

* `days_past`, `days_future` and `max_channels` bound each source, see the table above.
* A target holds at most 2,000,000 generated programmes. Channels above this limit or above `max_channels` are skipped
  with a warning in the log.
* Titles are cut at 512 bytes. A title that renders empty falls back to the channel name, for `gap_fill` to
  `No programme entry`.

##### Debugging

Each update logs one line per source and target with the number of channels matched by each strategy (`channel_name`,
`name_pattern`, `gap_fill`) or skipped because of a real guide (`skipped_real_epg`), and the number of strategy
attempts that missed a pattern (`pattern_missed`) or had an unreadable time (`bad_time`). `pattern_missed` and
`bad_time` count strategy attempts rather than channels, so a miss caught by a later strategy counts in both:

```text
Target 'main', generated EPG 'sport_events': channel_name=3, name_pattern=12, gap_fill=0, skipped_real_epg=1, ...
```

With log level `debug`, up to five names that a strategy missed are listed as well. See also
[Troubleshooting](../troubleshooting.md#7-no-generated-guide-for-a-channel).

---

### 2.4 Provider Aliases (`aliases` & `batch://`)

Tuliprox allows you to pool multiple subscriptions from the same provider into a single logical source.
By merging these "aliases," Tuliprox tracks connection availability across all accounts, ensuring that if one
subscription is at its limit,
the next available connection from the pool is used.

#### Defining Aliases in YAML

Aliases are ideal for a small number of fixed accounts. Note that in YAML, `max_connections: 0` signifies "unlimited,"
which is the default setting.

```yaml
inputs:
  - type: xtream
    name: my_provider # Mandatory: Used for stable UUID generation
    url: 'http://provider.net'
    username: sub_1
    password: pw1
    max_connections: 1
    aliases:
      - name: my_provider_2
        url: 'http://provider.net'
        username: sub_2
        password: pw2
        priority: 1
        max_connections: 2
        exp_date: "2028-11-30 12:00:00"
        enabled: true
```

**Result:** Tuliprox treats this as a single provider source with a total pool of 1 + 2 = **3** concurrent connections.

**Main fields and aliases.** Without aliases, `url`, `username` and `password` of the input are mandatory. With
aliases you can leave all three empty: the input then works like a batch input, and its first enabled alias becomes
the main account. If you fill in `url`, `username` and `password` are mandatory again; a partly filled main account is
rejected.

#### YAML Alias Fields

Alias entries use the same effective connection attributes as a normal input account. The input-level `headers`,
`epg`, `options`, `persist`, `method`, `panel_api`, `cache_duration`, and provider failover settings remain inherited
from the parent input; the alias fields below override the concrete account/connection identity. Outgoing proxy routing
for an alias is configured centrally under [`proxies:`](./config.md#named-outgoing-proxies-proxies) in `config.yml`
(taking precedence over input and provider assignments; without its own assignment, an alias inherits its parent
input's proxy, otherwise the proxy of the provider its own URL resolves to).

| Parameter                 | Type   | Required | Default | Technical Impact & Details                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                       |
| ------------------------- | ------ | -------- | ------- | -------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `id`                      | Int    | No       |         | Internal/generated alias ID. Normally omit this; Tuliprox assigns IDs from the input/alias order during config preparation.                                                                                                                                                                                                                                                                                                                                                                                                      |
| `name`                    | String | Yes      |         | Unique alias name. Used for stable playlist UUID generation and consistent channel numbering across updates. Names of inputs and aliases must be unique across all inputs; a duplicate stops config loading with an error naming both inputs.                                                                                                                                                                                                                                                                                    |
| `url`                     | String | Yes      |         | Provider base URL, playlist URL, or `provider://<name>` reference. For M3U aliases, credentials can also be extracted from the URL query parameters.                                                                                                                                                                                                                                                                                                                                                                             |
| `username`                | String | Xtream   |         | Account username. Mandatory for regular Xtream YAML aliases. Optional for M3U aliases when credentials are embedded in the playlist URL.                                                                                                                                                                                                                                                                                                                                                                                         |
| `password`                | String | Xtream   |         | Account password. Mandatory for regular Xtream YAML aliases. Optional for M3U aliases when credentials are embedded in the playlist URL.                                                                                                                                                                                                                                                                                                                                                                                         |
| `priority`                | Int    | No       | `0`     | Connection selection priority for this alias. Lower numbers have higher priority; negative numbers are allowed.                                                                                                                                                                                                                                                                                                                                                                                                                  |
| `max_connections`         | Int    | No       | `0`     | Allowed concurrent streams for this alias. In YAML, `0` means unlimited/no explicit limit.                                                                                                                                                                                                                                                                                                                                                                                                                                       |
| `exp_date`                | Mixed  | No       |         | Account expiration. Supports `"YYYY-MM-DD HH:MM:SS"` interpreted as UTC or Unix timestamps in seconds. Xtream dates participate in the automatic refresh described below.                                                                                                                                                                                                                                                                                                                                                        |
| `enabled`                 | Bool   | No       | `true`  | If `false`, this alias is ignored when Tuliprox builds the usable connection pool.                                                                                                                                                                                                                                                                                                                                                                                                                                               |
| `account_disabled_reason` | Enum   | No       | `auto`  | Reason for `enabled: false`: `auto` or `manual`. A missing value means `auto`. A panel renewal or a panel API credential update clears an automatic exclusion; saving new credentials for the alias in the source editor does not. A `manual` exclusion is never cleared automatically and the reason is dropped when the alias is enabled again. Saving the form with the alias still disabled keeps an automatic exclusion automatic; to make it manual in the editor, enable the alias, save, then disable it again and save. |

#### Playlist Account Selection

A playlist update downloads with the input's own account. Tuliprox skips it when it is disabled or its `exp_date` has
passed, and uses the first enabled alias that has not expired instead.

For Xtream inputs, the update logs in before the download. When the provider refuses the account, the same update
continues with the next usable alias. The provider refuses an account when it reports it as blocked (for example
banned or disabled) or expired, or when it answers the login with HTTP 401 or 403. Each account is logged in at most
once per update, and only after the account before it was refused. An alias with the same URL, username and password
as a refused account is skipped. An unreachable provider, a server error or any other HTTP status does not switch to
an alias: every account of that provider would fail the same way.

M3U inputs follow the same rule for playlist downloads: only HTTP 401 or 403 from the provider moves on to the next
usable account, and an alias whose URL, username and password equal a refused account is skipped. An unreachable
provider, a timeout, a server error or any other HTTP status returns the error at once, without trying another
account.

#### Account cooldown

When a stream open on an account of a multi-account input is refused with HTTP 401, 403 or 429, the account goes
into cooldown for 15 seconds. Each further refusal on that account doubles the cooldown, up to 300 seconds; a
successful stream open on the account ends the cooldown. A refusal that comes 300 seconds or more after the last
cooldown ended starts again at 15 seconds. The cooldown is a preference, not a refusal: while it
lasts, new streams go to another account that has capacity. Streams that already run on the account keep running.

When no other account has capacity, an account in cooldown can still get the stream. HLS segment and playlist
fetches and server errors (for example 502) never start a cooldown. An input with only one usable account is
never cooled down.

#### Automatic Xtream Expiration Refresh

In server mode, Tuliprox runs an autonomous task that refreshes expiration dates for enabled Xtream inputs and aliases.
It calls the account's standard `player_api.php` endpoint with the configured URL, username, and password. This does not
require a reseller Panel API key and continues to work when `panel_api` provisioning is absent or disabled.

To limit provider traffic and avoid bans, the task uses these fixed rules:

* Accounts without an expiration date, or whose expiration is at most three days away, are eligible for refresh.
* An eligible account is queried at most once every 24 hours.
* Requests to accounts belonging to the same configured panel, including aliases, are spaced at least five minutes
  apart.
* Transport errors, HTTP 403/429 responses, and server errors put the complete panel into a six-hour cooldown.

Successful non-expired updates are collected for up to 15 minutes and then persisted as a batch. An expiration date at
or before the current time is persisted immediately and the account is set to `enabled: false`. Disabled accounts are
not queried and are not re-enabled automatically.

Tuliprox updates the main source YAML and local `xtream_batch` alias CSV files in place. Before changing either file it
creates a timestamped copy in `backup_dir`; CSV comments, column order, unknown columns, and environment placeholders
are preserved. The in-memory source configuration is refreshed once per persisted batch, without triggering a second
reload for Tuliprox's own file write.

Throttle and pending-batch state is stored in `{storage_dir}/xtream_expiry_state.json`, so restarts do not reset request
limits or discard already fetched expiration dates. The intervals above are currently fixed and have no configuration
keys.

---

#### Batch CSV Offloading (`batch://`)

For managing dozens or hundreds of accounts, Tuliprox supports offloading alias definitions to local CSV files using the
`batch://` scheme.

| Scheme                   | Description                    |
|:-------------------------|:-------------------------------|
| `batch://./file.csv`     | Relative path to the CSV file. |
| `batch:///path/file.csv` | Absolute path to the CSV file. |

> **Note:** Batch inputs only support local filesystem paths. Schemes like `http(s)://`, `file://`, or `provider://`
> are rejected for batch URL definitions. If an input `url` starts with `batch://`,
> Tuliprox automatically sets the corresponding batch type for `xtream`, `m3u`, or `stalker` inputs.

#### Batch CSV Formats

Batch files use a semicolon (`;`) as a separator. Unlike standard YAML config, the default for `max_connections` in CSV
files is **1**.

Fields that contain `;`, `"` or start with `#` can be written in double quotes (RFC 4180, `""` for a literal quote),
but only in a file that contains the line `#!quoted-fields` (right after the `#name;...` header). A file without
that line is read as plain text, so quote characters in older files stay part of the value. Tuliprox adds the line
whenever it rewrites a whole batch file. A whole-file rewrite writes the expanded values back into the file, so an
env placeholder such as `${env:NAME}` is replaced by its resolved value. The in-place account patch keeps the
placeholders of the fields it does not change; a field it writes (`exp_date` after an expiry refresh, `enabled`
when the account is disabled) gets the plain value. Stalker alias presets
(`auth_mode`, `mag_preset`, `endpoint_preference`) left empty are inherited from the input; a value, even the default
one, overrides it.

##### `XtreamBatch`

Used for Xtream Codes API accounts.

```yaml
inputs:
  - type: xtream_batch
    name: my_provider
    url: 'batch://./xtream_aliases.csv'
```

**CSV Structure:**

```csv
#name;username;password;url;max_connections;priority;exp_date;enabled
my_provider_1;user1;password1;http://p1.com:80;1;0;2028-11-23 12:34:23;true
my_provider_2;user2;password2;http://p2.com:8080;1;1;1732365263;true
```

##### `M3uBatch`

Used for plain M3U playlist URLs.

```yaml
inputs:
  - type: m3u_batch
    name: m3u_pool
    url: 'batch:///etc/tuliprox/m3u_aliases.csv'
```

**CSV Structure:**

```csv
#url;max_connections;priority;enabled
http://p1.com/get.php?username=u1&password=p1;1;0;true
http://p2.com/get.php?username=u2&password=p2;1;5;true
```

##### `StalkerBatch`

Used for Stalker/Ministra portals. The complete portal path is retained, so URLs such as `/c/` must be included in
the CSV. The following credentials-based example uses [`config/stalker_aliases.csv`](../../../config/stalker_aliases.csv):

```yaml
inputs:
  - type: stalker_batch
    name: stalker_pool
    url: 'batch://./config/stalker_aliases.csv'
    stalker:
      catalog_max_pages: 1000
```

**CSV Structure:**

```csv
#name;url;username;password;mac_address;auth_mode;mag_preset;endpoint_preference;max_connections;priority;exp_date;enabled
portal_primary;http://portal.example/c/;account1;secret1;00:1A:79:12:34:56;mac_plus_credentials;mag254_strict;portal;1;0;;true
portal_backup;https://backup.example/stalker_portal/c/;account2;secret2;;credentials_only;generic_safe;auto;1;10;;true
```

Columns are selected by the header and may appear in any order. `mac_address`, `auth_mode`, `mag_preset`, and
`endpoint_preference` are optional per-alias Stalker fields. An alias with no Stalker-specific values inherits the
complete parent configuration; otherwise empty enum fields use their normal defaults. Other device fields, size caps,
and the catalog page limit are configured on the parent input in the Web UI or YAML and inherited by every CSV alias. The
exception is an alias with a MAC address of its own: it does not inherit the serial number, the device IDs and the
signature. Accounts that need them are configured as aliases in the Web UI or YAML.

#### Field Specifications

| Parameter                     | Technical Impact & Details                                                                                                                                                                                                                                                                                                                                                                    |
| ----------------------------- | --------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| **`url`**                     | Provider base URL or full M3U playlist URL. Required in CSV rows.                                                                                                                                                                                                                                                                                                                             |
| **`name`**                    | **Crucial:** The first alias is automatically renamed with the `name` from the input definition (e.g., `my_provider_1` gets `my_provider`). This is necessary for stable playlist UUID generation and consistent channel numbering across updates.                                                                                                                                            |
| **`username`**                | Xtream or Stalker account username. For M3U CSV rows, Tuliprox can also extract credentials from the URL query parameters.                                                                                                                                                                                                                                                                    |
| **`password`**                | Xtream or Stalker account password. For M3U CSV rows, Tuliprox can also extract credentials from the URL query parameters.                                                                                                                                                                                                                                                                    |
| **`mac_address`**             | Stalker alias MAC address. Required by `mac_only` and `mac_plus_credentials`; optional for credentials-only authentication.                                                                                                                                                                                                                                                                   |
| **`auth_mode`**               | Stalker alias authentication mode: `auto`, `mac_only`, `credentials_only`, or `mac_plus_credentials`.                                                                                                                                                                                                                                                                                         |
| **`mag_preset`**              | Stalker alias MAG profile: `generic_safe`, `mag250_legacy`, `mag254_strict`, or `ministra_modern`.                                                                                                                                                                                                                                                                                            |
| **`endpoint_preference`**     | Stalker portal endpoint selection: `auto`, `server_load`, or `portal`.                                                                                                                                                                                                                                                                                                                        |
| **`max_connections`**         | Defines allowed concurrent streams. Default in CSV is **1**.                                                                                                                                                                                                                                                                                                                                  |
| **`priority`**                | Lower numbers = higher priority. `0` is higher than `1`. Negative numbers (e.g., `-1`) are allowed for top-tier priority. Items with the lowest values are processed first.                                                                                                                                                                                                                   |
| **`exp_date`**                | Account expiration. Supports `"YYYY-MM-DD HH:MM:SS"` interpreted as UTC or Unix timestamps in seconds. Used for auto-cleanup or Panel API sync.                                                                                                                                                                                                                                               |
| **`enabled`**                 | Enables/disables a CSV alias row. Empty values, `1`, `t`, and `true` are treated as enabled; `0`, `f`, or `false` disable the alias.                                                                                                                                                                                                                                                          |
| **`account_disabled_reason`** | Optional reason for a disabled row: `manual` or `auto`. A missing column or value means `auto`. A `manual` row is never re-enabled automatically. A panel renewal or a panel API credential update clears an automatic exclusion; editing the row credentials in the source editor does not. Tuliprox writes this column only when at least one row is `manual`; files without it stay valid. |

---

### 2.5 Staged Sources (`staged`)

The **staged input** is a first-class input type for pre-formatted playlists. Tuliprox overlays the selected clusters
of the linked provider with the staged groups, then stores the merged result in that provider input. Stream delivery
and API requests continue to use the provider input.

This is useful when an external playlist editor already has the desired channel order, groups, and original stream IDs.
A staged playlist is typically a restructured copy of the provider playlist: the streams stay the same, while group
names, channel names, and their order may differ. For example, an IPTV editor can provide the Live playlist layout while
the actual streams are still opened against the Xtream or M3U provider.

**Data flow:**

* `staged input -> provider input`: the staged input is an overlay for that provider. Inside the clusters listed in
  `staged.clusters`, an `m3u` staged playlist determines all groups and channels. An `xtream` staged playlist replaces
  matching provider categories and keeps unmatched provider categories. Clusters not listed are loaded from the provider
  input itself.
  The merged playlist is persisted under the provider input, and streaming/API requests still target the provider input.
* `staged input -> target` is not supported. Use a normal `m3u` or `xtream` input if the source should be connected
  directly to a target.

**Overlay matching (`xtream` providers):**

* Matching is ID-driven. A staged group overlays the provider category that owns its staged stream IDs, strongest overlap
  first; when that category is already claimed by a stronger overlap, the group's next-ranked category is used. A group
  with known provider stream IDs that loses the assignment is added as a new category. When none of its stream IDs are
  known, an `xtream` staged group is resolved by category ID; an `m3u` staged group skips that step because its category
  IDs are positional. The group title acts as a last resort. A group title therefore never overrides a stream ID match,
  so a renamed or split group cannot take over an unrelated category by accident.
* The overlaid category keeps its own category ID; the staged playlist supplies the group name and channel order.
  With `staged_type: m3u`, it also supplies the group order.
* Known streams keep their provider playback URL, including a direct source URL. New streams use the provider address and
  credentials; for VOD, the staged stream's container metadata supplies the extension when available.
* Every staged channel needs a numeric provider stream ID in its `header.id`, either from an `xui-id` / `cuid`
  attribute or from the numeric last URL segment. Rows without one are skipped, a single warning per group reports how
  many rows were dropped. A group with no usable channels is omitted for `m3u` staged input; for `xtream` staged input,
  a matching provider category stays in place.
* A staged group that matches no provider category is added as a new category. Its category ID is reused when it is
  still free, otherwise Tuliprox assigns an unused ID, so two groups of one cluster never share an ID.

For every other provider type the staged groups of a listed cluster are taken as they are: their group IDs, URLs, and
channel IDs stay unchanged, and the clusters they cover are replaced completely.

#### Configuration Example (Provider With Staged Live Overlay)

In this setup, Live-TV comes from the external staged playlist, while VOD and Series come from the original Xtream
provider.

```yaml
inputs:
  - name: provider_main
    type: xtream
    url: http://provider-a.example:8080
    username: main_user
    password: main_pass
  - name: provider_main_editor_live
    type: staged
    url: http://editor.example/provider-main-live.m3u
    staged:
      for_input: provider_main
      clusters: [live]
```

#### Parameters

| Parameter               | Type   | Required | Default | Technical Impact & Background                                                                         |
|:------------------------|:-------|:--------:|:--------|:------------------------------------------------------------------------------------------------------|
| `type`                  | Enum   |   Yes    |         | Must be `staged`.                                                                                     |
| `staged_type`           | Enum   |    No    | `m3u`   | Format of the staged source. Allowed: `m3u`, `xtream`.                                                |
| `url`                   | String |   Yes    |         | Download URL (HTTP/HTTPS) or local file path. For `staged_type: xtream`, use the base hostname:port.  |
| `username` / `password` | String |   Yes    |         | Mandatory only if `staged_type: xtream`. Not inherited from the provider input.                       |
| `method`                | Enum   |    No    | `GET`   | HTTP request method (`GET` or `POST`). Not inherited from the provider input.                         |
| `headers`               | Dict   |    No    |         | Custom HTTP headers for the staged download. Not inherited from the provider input.                   |
| `staged.for_input`      | String |   Yes    |         | Provider input name. Must reference a non-staged `m3u` or `xtream` input.                             |
| `staged.clusters`       | List   |    No    | all     | Clusters whose categories are overlaid from the staged input: `live`, `vod`, `series`.                |

#### Staged Cluster Behavior & Validation

`staged.clusters` names the clusters whose categories are overlaid from the staged input.

* The referenced provider supplies all clusters not listed in `staged.clusters`.
* Inside a listed cluster of an `xtream` provider, an `m3u` staged playlist determines which groups and channels appear.
  Provider categories without an `m3u` staged counterpart are omitted. With `staged_type: xtream`, unmatched provider
  categories remain available. For any other provider type the listed clusters are replaced entirely.
* `staged.for_input` must reference an existing non-staged `m3u` or `xtream` input.
* Each provider input can have at most one staged overlay.
* `staged.clusters` must not be empty.
* Source definitions must reference the provider input, not the staged input.
* Staged inputs do not use `priority`, `max_connections`, or `cache_duration`. The linked provider input controls
  stream limits and refresh cadence. If the provider input is still cached, Tuliprox does not query the staged input.

#### File Persistence (`persist`)

When using `persist` to save the staged data, follow these filename conventions:

* **For `m3u`:** Use a full filename template like `./staged_playlist_{}.m3u`.
* **For `xtream`:** Use a prefix template like `./staged_playlist_`.

---

### 2.6 Provider Panel API (`panel_api`)

Tuliprox can optionally interface with a provider's reseller panel API to automate account lifecycle management.
This allows the system to fetch credit balances, sync expiration dates, and automatically provision or renew alias
accounts based on demand.

> **Important:** Panel API accounts are managed as individual connections/aliases.
> Tuliprox does **not** assume unlimited provider access; each alias consumes a slot or credit according to your
> provider's rules.

```yaml
    panel_api:
      url: '[https://panel.provider.com/api.php](https://panel.provider.com/api.php)'
      api_key: 'YOUR_ADMIN_KEY'
      credits: "0.0" # Persisted credit balance, updated via account_info
      provisioning:
        timeout_sec: 65
        method: GET           # Probe method (HEAD, GET, or POST)
        probe_interval_sec: 10
        cooldown_sec: 120     # Wait time after successful probe for DB finalization
        offset: 12h           # Pre-expiry window (e.g., 15m, 5h, 1d)
      alias_pool:
        size: { min: auto, max: auto }
        remove_expired: true
      query_parameter:
        account_info: # Executed on boot/update to fetch credits
          - { key: action, value: account_info }
          - { key: api_key, value: auto }
        client_info: # Mandatory for syncing exp_date
          - { key: action, value: client_info }
          - { key: username, value: auto }
          - { key: password, value: auto }
          - { key: api_key, value: auto }
        client_new: # Create new account (type: m3u only)
          - { key: action, value: new }
          - { key: type, value: m3u }
          - { key: sub, value: '1' }
          - { key: api_key, value: auto }
        client_renew: # Renew existing account (type: m3u only)
          - { key: action, value: renew }
          - { key: type, value: m3u }
          - { key: username, value: auto }
          - { key: password, value: auto }
          - { key: sub, value: '1' }
          - { key: api_key, value: auto }
        client_adult_content: # Optional: Unlock adult content after new/renew
          - { key: action, value: adult_content }
          - { key: username, value: auto }
          - { key: password, value: auto }
          - { key: api_key, value: auto }
```

---

#### Configuration Parameters

| Block / Parameter  | Type   | Default | Technical Impact & Background                                                                                                                                |
|:-------------------|:-------|:--------|:-------------------------------------------------------------------------------------------------------------------------------------------------------------|
| `url`              | String |         | The base endpoint for the provider's reseller API.                                                                                                           |
| `api_key`          | String |         | Your reseller administrative key.                                                                                                                            |
| **`alias_pool`**   | Object |         | Controls the lifecycle of active aliases.                                                                                                                    |
| ↳ `size.min`       | Mixed  | `1`     | Min accounts to keep. `number` or `auto`. If `auto`, it uses the count of enabled Tuliprox users (Active/Trial, not expired) mapped to this input's targets. |
| ↳ `size.max`       | Mixed  | `1`     | Upper bound for aliases. If `auto`, checks are triggered upon user add/update.                                                                               |
| ↳ `remove_expired` | Bool   | `false` | If `true`, removes expired accounts from `source.yml` or batch CSVs during boot/update. (The root input is never removed).                                   |
| **`provisioning`** | Object |         | Verification and renewal logic.                                                                                                                              |
| ↳ `offset`         | String | `None`  | Pre-expiry window. If `now + offset > exp_date`, Tuliprox fires `client_renew` (falls back to `client_new`).                                                 |
| ↳ `timeout_sec`    | Int    | `65`    | Max wait time for probing a new account before continuing boot/update.                                                                                       |
| ↳ `method`         | Enum   | `HEAD`  | HTTP method for probes (`HEAD`, `GET`, `POST`).                                                                                                              |
| ↳ `cooldown_sec`   | Int    | `0`     | Extra wait time after a successful probe to mitigate 5XX errors during provider provisioning.                                                                |

---

#### Runtime Logic & Dynamic Values (`auto`)

The keyword `auto` acts as a placeholder for Tuliprox to inject runtime values dynamically into query parameters:

* **`api_key: auto`**: Replaced by `panel_api.api_key`.
* **`username / password: auto`**: Replaced by the specific credentials of the account being queried, renewed, or
  probed.

#### Response Evaluation & Fallback Logic

Tuliprox processes all Panel API responses as JSON and strictly requires `status: true`.

* **`account_info`**: Extracts the `credits` field and persists it. Uses root input credentials if `auto` is specified.
* **`client_info`**: Syncs the `expire` field, normalizing the timestamp/date to UTC.
* **`client_new`**: Attempts to extract `username` and `password` directly.
  * **Fallback:** If fields are missing, Tuliprox parses a `url` field within the JSON response to extract credentials
    from the query string.
  * Failure to derive credentials results in a failed operation and no alias persistence.
* **`client_renew`**: Updates the expiration date without modifying existing credentials.
* **`client_adult_content`**: Optionally executed after `client_new` or `client_renew` to toggle adult content settings
  on the provider side. Requires `status: true` for success.

---

### 2.7 Media server inputs (`plex`, `emby`, `jellyfin`, `silo`)

Inputs of `type: plex`, `type: emby`, `type: jellyfin` and `type: silo` import the movie and TV libraries you select from a media
server into the playlist, so they can be mapped, filtered and published through targets like any other input. The
server stays the owner of the files: Tuliprox does not copy media, it proxies **direct play** on demand.

All four types share the `media_server` block and the rules below. A media server input must not use `aliases`,
`epg`, `panel_api` or `provider` failover definitions, and its `url` must not use the `batch://` or `provider://`
schemes. The `media_server` block and at least one entry in `media_server.libraries` are mandatory.

#### The `media_server` block

Unknown keys inside `media_server` are rejected while loading the configuration.

| Field                           | Type   | Required       | Default | Description                                                                                                                                                           |
|:--------------------------------|:-------|:---------------|:--------|:----------------------------------------------------------------------------------------------------------------------------------------------------------------------|
| `libraries`                     | List   | Yes            |         | Libraries to import. Each entry is a library name or an object (see [Library selectors](#library-selectors)). Empty entries are rejected.                             |
| `token`                         | String | See below      |         | Plex: PMS token for direct access. Emby/Jellyfin/Silo: access token sent as `X-Emby-Token` (Emby) or in the `Authorization: MediaBrowser` header (Jellyfin/Silo).     |
| `api_key`                       | String | See below      |         | Emby/Jellyfin/Silo only: server API key. It is sent exactly like `token` (never as a `?api_key=` query parameter). Ignored when `token` is set.                       |
| `user_id`                       | String | No             |         | Emby/Jellyfin/Silo only: user whose library views and items are listed. Required for non-admin tokens on Emby/Jellyfin (see [Emby and Jellyfin](#emby-and-jellyfin)). |
| `account_token`                 | String | Plex, no `url` |         | Plex only: plex.tv account token used to discover the server when `url` is omitted.                                                                                   |
| `server_id`                     | String | No             |         | Plex only: machine identifier of the server. With `url` it is verified against the server; without `url` it selects the server.                                       |
| `server_name`                   | String | No             |         | Plex only: friendly name of the server, used like `server_id`.                                                                                                        |
| `prefer_https`                  | Bool   | No             | `true`  | Plex only: with account discovery, try `https` connections before `http` ones.                                                                                        |
| `allow_relay`                   | Bool   | No             | `false` | Plex only: with account discovery, allow plex.tv relay connections (tried last).                                                                                      |
| `catalog.page_size`             | Int    | No             | `100`   | Items requested per page. Must be greater than `0`.                                                                                                                   |
| `catalog.request_delay_ms`      | Int    | No             | `250`   | Pause in milliseconds between two catalog page requests, to keep the load on the server low.                                                                          |
| `catalog.include_media_sources` | Bool   | No             | `true`  | Emby/Jellyfin/Silo: request `MediaSources` to pick the file to play and to fill container, codec, bitrate and duration. See [Playback](#media-server-playback).       |
| `collection_groups`             | List   | No             |         | Rules that move the titles of collections into their own groups. See [Collection groups](#collection-groups).                                                         |

#### Credentials per server type

Input-level `url`, `username` and `password` sit next to `media_server`, not inside it.

##### Plex

* **Direct access:** set `url` to the Plex Media Server and `media_server.token`. `server_id` and `server_name`
  are optional checks against the server identity.
* **Account discovery:** omit `url` and set `media_server.account_token` plus `server_id` or `server_name`. The
  server is looked up on plex.tv; `prefer_https` and `allow_relay` steer the connection choice.

##### Emby and Jellyfin

`url` is mandatory. The server URL may carry a path prefix, for example `https://media.example.invalid/jellyfin` or
`http://192.0.2.10:8096/emby`; the prefix is kept for every request, with or without a trailing slash.

Credentials are resolved in this order, the first one present wins:

1. `media_server.token`
2. `media_server.api_key`
3. Login with the input's `username` and `password` (`POST /Users/AuthenticateByName`).

At least one of them is mandatory. A configured `token` or `api_key` is used as is; if the server rejects it
(`401`), the update fails with an authentication error. A token obtained by login is kept in a process-wide session
that is shared by every request of the same input, so concurrent playback and refreshes log in only once. If the
server invalidates that token (expired session, server restart), the next request logs in again once and is
retried. The device identity sent to the server is derived from the input name and user name, so a restart of
Tuliprox replaces its previous session on the server instead of adding a new device.

| Server   | How the token is sent                                                                              |
|:---------|:---------------------------------------------------------------------------------------------------|
| Emby     | `X-Emby-Token` header, with the client identity in `X-Emby-Authorization`.                         |
| Jellyfin | Only `Authorization: MediaBrowser Client=..., Device=..., DeviceId=..., Version=..., Token="..."`. |

Jellyfin requests never carry `X-Emby-Token`, `X-MediaBrowser-Token`, `X-Emby-Authorization` or an `api_key` query
parameter. These legacy authentication methods are deprecated since Jellyfin 10.11 and removed in Jellyfin 12.0, so
imports keep working there. The token is never placed in a URL.

`user_id` decides which library list is used:

* **With a user** (`user_id` configured, or the user returned by the login): the libraries visible to that user are
  listed and items are requested in the context of that user. A configured `user_id` takes precedence over the
  user returned by the login.
* **Without a user** (`token` or `api_key` and no `user_id`): the server-wide library list
  (`/Library/VirtualFolders`) is used. This requires an administrator token or API key. A non-admin token fails
  with an authentication error; set `user_id` to the user that owns the token in that case.

##### Silo

`url` is mandatory and points at Silo's Jellyfin compatibility interface.

* **Compatibility port:** Jellyfin compatibility must be enabled in Silo. By default, the compatibility listener
  runs on port `8096`, which is separate from the main Silo web application port. Point `url` at the compatibility
  port (for example `http://192.0.2.10:8096` or `https://silo.example.invalid:8096`). If discovery receives an HTML
  response, the input was pointed at the main web UI port rather than the compatibility port.
* **Authentication:** Logging in with `username` and `password` is the recommended mode. Use a dedicated non-admin
  household user rather than the server administrator account.
* **API key mode:** When `api_key` or `token` is configured without `user_id`, Tuliprox resolves the user automatically
  via `GET /Users/Me` and queries `/UserViews`. Silo compat accepts only unscoped admin-owned API keys and does not
  support `/Library/VirtualFolders`.
* **Season synthesis:** Silo carries season identifiers (`SeasonId`, `ParentIndexNumber`) directly on episodes rather
  than publishing standalone season catalog entries. When a library season query returns an empty list, Tuliprox
  synthesizes the season hierarchy automatically from episode metadata without additional HTTP round-trips.

#### Library selectors

`libraries` lists what to import. Each entry is either a plain library name or an object:

```yaml
libraries:
  - Movies                       # by name
  - id: LIBRARY_ID               # by library id (Emby/Jellyfin) ...
    kind: tvshows
  - key: "2"                     # ... or by section key (Plex)
    kind: movies
```

* A plain string, or `name`, matches the library title exactly (case-sensitive, surrounding spaces ignored).
* `id` and `key` are interchangeable and match the library's stable identifier. If several of `id`, `key` and `name`
  are given, a library matching any of them is selected.
* `kind` (`movies` or `tvshows`, aliases `shows` and `series`) additionally requires the library to be of that
  kind. A library of another kind does not match.
* Every selector must resolve to exactly one library: no match fails the update (`selected library was not
  visible`), several matches fail it (`selected library name was ambiguous`). Use `id` to disambiguate.

Only libraries of the types **movies** (`movies` on Emby/Jellyfin, `movie` on Plex) and **TV shows** (`tvshows`,
`show`) are imported. A selected library of any other type, such as `mixed`, `boxsets`, `music` or `homevideos`, is
skipped and nothing is imported from it. Collections are not
libraries; their members appear through their own library and can be sorted with
[collection groups](#collection-groups).

#### Collection groups

Without `collection_groups` every title is in the group of its library. A rule moves the movies and series of matching
collections into a group of their own. It works the same for the collections of Plex, also smart ones, and for the box
sets of Emby, Jellyfin and Silo.

```yaml
media_server:
  token: ${env:MEDIA_SERVER_TOKEN}
  libraries:
    - Movies
    - Shows
  collection_groups:
    - pattern: '^(Netflix|Disney\+) (Movies|Shows)$'
      group: '$1'
    - pattern: '^Oscars'
```

| Field     | Type   | Required | Description                                                                                          |
|:----------|:-------|:---------|:-----------------------------------------------------------------------------------------------------|
| `pattern` | String | Yes      | Regular expression matched against the title of the collection.                                      |
| `group`   | String | No       | Name of the group. `$1` or `${name}` insert captures of `pattern`. Without it: the collection title. |

* The first rule that matches the title of a collection decides. When its captures leave the group empty, the
  collection moves nothing. An empty `group` counts as not set.
* A `group` that names a capture the pattern does not have is refused. Write `${1}_new` when text follows directly,
  because `$1_new` stands for a capture called `1_new`.
* A title in several collections goes to one group: the rule that comes first wins, then the order of the server.
* Episodes follow their series. A collection that holds only single episodes or seasons moves nothing.
* Titles of libraries that are not selected are not imported, also when a collection contains them.
* The collections are read with every update of the input, with `catalog.page_size` and `catalog.request_delay_ms`. When
  the server fails to answer, the update fails and the last playlist stays. Without rules nothing is requested.

#### What is imported

For Emby and Jellyfin the import reads, per selected library:

* **Movies** and, for TV libraries, **series**, **seasons** and **episodes**, with title, year, release date,
  provider ids (TMDB, IMDb, TVDB), summary, genres, studio or network, content and audience rating, cast and crew,
  and, when `catalog.include_media_sources` is enabled, container, codec, resolution, bitrate and duration.
* The **primary image** of every item that has one, plus the **backdrops** of movies and series in server order.
  A season's primary image becomes that season's cover in `get_series_info`; a season without one publishes no
  cover, never the show poster. Movie backdrops appear in the VOD `info.backdrop_path` and, for a matched
  catalogue airing, as `<image type="backdrop">` in `xmltv.php`. Series backdrops appear in both `get_series` and
  `get_series_info`; a series without backdrops publishes an empty list there, never its poster.
* Every library becomes its own playlist group named after the library (for example `Movies 1`, `Movies 2`), so it
  appears as a separate category in Xtream, M3U and all other outputs. Libraries with the same name on one input are
  merged into one group. Items of libraries not present in the catalog fall back to `Media Server Movies` /
  `Media Server Series`. [Collection groups](#collection-groups) change the group of single titles.

Items are skipped or marked as follows:

* Missing episodes and movies (`LocationType: Virtual`, items the server knows but has no file for) are not
  imported.
* Items without a name are imported with a generic title such as `Jellyfin Movie`; items without an id are skipped.
* Items whose media sources are all remote (`Protocol` other than `File`, `IsRemote`, or `.strm` entries) are
  imported but not playable: Tuliprox does not proxy them, which also prevents a server library that is fed by
  Tuliprox's own STRM output from looping back into Tuliprox. Requesting such an item fails because no stream can be
  opened ("no direct playable source" is logged). This detection needs the media source data, so it only applies
  while `catalog.include_media_sources` is `true`.
* When `catalog.include_media_sources` is `true` and an item reports no media source at all, it is also imported as
  not playable.

An update reads all selected libraries completely before anything is published; an error while reading any of them
fails the input update instead of producing a partial catalog.

#### Updating

The input card in the **Update** tab of the Web UI offers **Update** and **Refresh** for Plex, Emby and Jellyfin
inputs. There is no **Force Update** for these inputs. An update contacts the server and reads all selected
libraries; to keep the load low, requests are paged by `catalog.page_size` with `catalog.request_delay_ms` between
pages.

#### Media server playback

Playlist entries of a media server input point to Tuliprox, never to the media server:

* **Direct play proxy:** a play request is answered by streaming the original file from the server through
  Tuliprox (Emby/Jellyfin: `/Videos/{id}/stream?static=true`, with the selected `mediaSourceId`). `Range` requests
  are forwarded, so seeking works and the server's `206` status and `Content-Range` are passed on. Nothing is
  transcoded.
* **Artwork:** posters are fetched from the server on demand (`Primary` image, using the image tag so changes are
  picked up) and served by Tuliprox. Movie and series backdrops are fetched the same way by their server index
  (`Backdrop` image with its position), so every published backdrop link serves its own image.
* **No credentials for clients:** the server URL, token, API key and password are never part of playlists, redirects
  or responses. Only `Content-Type`, `Content-Length`, `Content-Range`, `Accept-Ranges`, `ETag` and `Last-Modified`
  are passed from the server to the client.
* **Media source choice (Emby/Jellyfin):** the first local file source is used; a source that supports direct
  play or direct stream is preferred. With `catalog.include_media_sources: false` no source is selected and the
  server's default source is played.

#### Examples

Plex, direct access:

```yaml
inputs:
  - name: plex_home
    type: plex
    url: http://192.0.2.20:32400
    enabled: true
    media_server:
      token: YOUR_PMS_TOKEN
      libraries:
        - Movies
        - name: TV Shows
          kind: tvshows
```

Emby with an API key (server-wide library list, requires an administrator key):

```yaml
inputs:
  - name: emby_main
    type: emby
    url: http://192.0.2.10:8096/emby
    enabled: true
    media_server:
      api_key: YOUR_EMBY_API_KEY
      libraries:
        - Movies
        - Series
```

Jellyfin with a login, behind a reverse proxy with a path prefix:

```yaml
inputs:
  - name: jellyfin_main
    type: jellyfin
    url: https://media.example.invalid/jellyfin
    username: tuliprox
    password: YOUR_PASSWORD
    enabled: true
    media_server:
      libraries:
        - Movies
        - name: Shows
          kind: tvshows
      catalog:
        page_size: 200
```

The login bootstraps the token and the user id; use a dedicated Jellyfin user that can see the selected libraries.

Silo with username/password login on the Jellyfin compatibility port:

```yaml
inputs:
  - name: silo_main
    type: silo
    url: http://192.0.2.10:8096
    username: household_user
    password: YOUR_PASSWORD
    enabled: true
    media_server:
      libraries:
        - Movies
        - Series
```

---

### 2.8 Clip Detection (`clip_detection`)

Providers sometimes answer an offline live channel with a short placeholder clip instead of an HTTP error. Because
a live stream has no fixed end, clip detection lets an input opt into rules that reject such responses when opening
a Live failover group member so failover can try the next member.

Without `clip_detection` (or with an empty `rules` list), no clip detection runs for that input's channels.

```yaml
inputs:
  - name: provider_a
    clip_detection:
      rules:
        - filter: 'Group ~ "Sports"'      # optional
          conditions:
            - content_length: { max: 64MB } # min and/or max, byte size units
            - header: { name: content-type, value: 'video/mp2t' }        # exact, case-insensitive
            - header: { name: server, regex: '^nginx' }                   # regex
            - header: { name: accept-ranges, present: true }              # present / absent
            - payload: ts                                                 # ts | hls | other
```

#### Scope and evaluation rules

* **Failover group open only:** Clip detection runs only when opening a member of a failover group. Single
  (non-group) streams are not affected.
* **Live members only:** Only `PlaylistItemType::Live` members (standard MPEG-TS live streams) are checked.
  Adaptive (`LiveHls`, `LiveDash`, `LiveUnknown`), catch-up, timeshift, VOD, and series streams are skipped.
* **Per-input rules:** In a mixed-input failover group, the rules of the active member's own input (or its parent
  input for aliases) apply.
* **Rule logic:** Each rule requires at least one condition. A rule matches when its optional `filter` (standard
  filter DSL, templates allowed, evaluated against the member channel) matches and **all** of its `conditions` match
  (`AND`). If **any** rule matches (`OR`), the member fails at start (`Stream` failure) and failover tries the next
  candidate.
* **Condition types:**
  * `content_length`: Parses `Content-Length` as an unsigned integer and checks `min <= length <= max` (bytes, or
    base-2 size units such as `KB`, `MB`, `GB`). At least one of `min` or `max` must be set and `min <= max`. A
    missing or non-numeric `Content-Length` header never matches.
  * `header`: Matches a response header name case-insensitively with exactly one of `value` (exact match,
    case-insensitive), `regex` (compiled at config load), or `present` (`true` or `false`).
  * `payload`: Matches the probed stream payload (`ts`, `hls`, or `other`, where `other` covers DASH manifests;
    unrecognized bodies already fail the probe).

---

## 3. Routing & Targets (`sources`)

This block links your inputs to one or more output targets and defines how Tuliprox transforms, filters, sorts, and
exports the resulting playlist.
Under `sources:`, you connect `inputs` from the `inputs` section of `source.yml` with one or more `targets`.

```yaml
sources:
  - inputs:
      - my_provider
    targets:
      - name: my_target
        filter:
          processing: 'Group ~ "News"'
          persist: 'EpgId IS NOT EMPTY'
        output:
          - type: m3u
```

### 3.1 `inputs`

`inputs` is a list of input names referencing entries defined in the `inputs` section of `source.yml`.

```yaml
sources:
  - inputs:
      - my_input_a
      - my_input_b
```

> **Note:** The `inputs` list only references previously defined input names. It does not define input behavior itself.

### 3.2 `targets`

A `target` defines the final transformed playlist that clients consume.
Tuliprox supports multiple targets per source, and each target can export to multiple output formats simultaneously.

```yaml
sources:
  - inputs:
      - my_provider
    targets:
      - name: my_target
        enabled: true
        processing_order: frm
        filter: 'Group ~ ".*"'
        rename: [ ]
        mapping: [ ]
        sort: { }
        options:
          ignore_logo: false
          epg_output:
            clear_invalid_ids: false
            adopt_guide_id_case: true
            lowercase_ids: false
            lowercase_xmltv_display_names: false
          share_live_streams:
            hls: false
            mpeg_ts: false
          remove_duplicates: false
        output:
          - type: xtream
        favourites: [ ]
        watch: [ ]
        use_memory_cache: false

  targets:
    - name: my_target
      processing_order: rmf
      filter: 'Group ~ "Sports.*"'
      rename:
        - field: group
          pattern: '^UK '
          new_name: ''
      mapping:
        - sports_map
      output:
        - type: m3u
```

#### Target Parameters

| Parameter          | Type          | Required | Default   | Technical Impact & Background                                                                                                                                                                                                |
|:-------------------|:--------------|:--------:|:----------|:-----------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------|
| `enabled`          | Bool          |    No    | `true`    | If set to `false`, Tuliprox skips building this target during normal processing. This reduces CPU, disk, and upstream workload, but the target can still be selected explicitly via CLI target execution if matched by `-t`. |
| `name`             | String        |    No    | `default` | Logical target name. Must be unique if not `default` (for `-t <target_name>` and separate output identities). `a b` and `a_b` share one storage directory and are rejected, naming both.                                     |
| `processing_order` | Enum          |    No    | `frm`     | Defines execution order for **F**ilter, **R**ename, and **M**ap. This directly changes which intermediate state downstream steps operate on and can therefore materially alter the final playlist result.                    |
| `filter`           | String or Map |    No    |           | Optional target filter. A string is the backward-compatible `processing` filter. A map can define optional `processing` and `persist` stages.                                                                                |
| `rename`           | List          |    No    |           | Regex-based transformations applied to selected fields. This is commonly used to normalize channel/group labels before sorting, mapping, or export.                                                                          |
| `mapping`          | List          |    No    |           | References mapping IDs from `mapping.yml` for advanced transformation logic. This is where deep structural rewriting and metadata normalization can be applied.                                                              |
| `sort`             | Object        |    No    |           | Defines ordering for groups and channels after transformations. This affects the final playlist structure seen by clients and can significantly improve navigation quality in IPTV players.                                  |
| `options`          | Object        |    No    |           | Target-level behavior switches such as logo suppression, duplicate removal, and shared live-stream handling. These options influence memory usage, playlist cleanliness, and reverse-proxy behavior.                         |
| `output`           | List          |   Yes    |           | Mandatory list of output formats. A single target can generate multiple output representations (e.g., `xtream`, `m3u`, `strm`, `hdhomerun`, `stremio`) from the same transformed result set.                                 |
| `curation`         | Object        |    No    |           | Optional target-wide catalog policy with Trakt and/or TMDB Trending sources. Mutually exclusive with legacy `output[].trakt`; see [target-wide curation](#target-wide-curation-curation).                                    |
| `favourites`       | List          |    No    |           | Duplicates final transformed channels into dedicated favorite groups after processing is complete. This adds curated views without changing the original group structure.                                                    |
| `watch`            | List          |    No    |           | Watch entries for this target: channel changes in matching groups and/or matching groups that appear or disappear. Changes are reported as Messaging events; see [Watch](#329-watch-watch).                                  |
| `use_memory_cache` | Bool          |    No    | `false`   | If enabled, the final playlist is cached in RAM to speed up M3U downloads and Xtream lists (in sorted-index order). Series season and episode details remain on disk to keep RAM usage lean.                                 |

---

### 3.2.1 `processing_order`

The processing order defines how Tuliprox applies:

* **F**ilter
* **R**ename
* **M**ap

Valid values are:

* `frm` (default)
* `fmr`
* `rfm`
* `rmf`
* `mfr`
* `mrf`

> **Note:** The selected processing order can change the final result significantly.
> For example, if renaming occurs before filtering, the filter must match the renamed state rather than the original
> source value.

`processing_order` only arranges the `processing`-stage mapping blocks around filter and rename. Mapping blocks that
opt into `stage: after_epg` always run once EPG enrichment has completed, regardless of `processing_order`.

---

### 3.2.2 `filter`

The target-level `filter` uses Tuliprox's filter DSL and is optional. The scalar form remains backward compatible and
runs at the `F` position of `processing_order`:

```yaml
filter: 'Group ~ "Sports.*"'
```

To filter the final transformed state, use the staged form. Both fields are optional, but at least one must be present:

```yaml
filter:
  processing: 'Type = live'
  persist: 'EpgId IS NOT EMPTY'
```

`processing` runs at the normal `F` position. The target then applies favourites, merges groups, performs post-merge
content deduplication, evaluates any configured curation selectors (Trakt and/or TMDB), and derives the base and Xtream appearance views.
`persist` runs after each view is sorted, numbered, and counted, immediately before output filters, watch evaluation, and
persistence. Output-level filters remain plain strings and have no configurable stage.

You can define complex strings or regex patterns exactly once in [template.yml](./template.md)
and call them by wrapping the template name in exclamation marks: `!MACRO_NAME!`.
For less verbose expression definitions, inline filter definitions are also supported.

Tuliprox supports the following filter expression types:

* Use `NOT` for exclusion logic
* Use `AND` / `OR` for boolean combinations
* Type Comparison: `Type = vod` or `Type = live` or `Type = series`
* Regular expression comparison: `([fieldname]) ~ "regexp"` <br>
  The `[fieldname]` can be `Group`, `Title`, `Name`, `Caption`, `Url`, `Genre`, `Input`, `EpgId` or `Type`.
* String comparison (case-insensitive, no regex needed):
  * Equal (`=`): `Group = "Sports"` matches the complete text `Sports`.
  * Not equal (`!=`): `Group != "Sports"` matches every other group name.
  * Substring: `Title CONTAINS "HD"`
  * Prefix: `Caption STARTSWITH "DE:"`
  * Case-insensitivity is ASCII-only: ASCII letters match regardless of case, non-ASCII characters must match
    exactly. `Title CONTAINS "cinéma"` matches `Cinéma` but not `CINÉMA`.
* Presence comparison: `EpgId IS EMPTY` matches a missing or empty field; `EpgId IS NOT EMPTY` matches a populated field.
  This is especially useful in a `persist` filter after `epg_output.clear_invalid_ids` has removed unresolved EPG IDs.
  `EpgId = EMPTY` and `EpgId != EMPTY` are accepted as aliases and normalize to the `IS` forms.
* Set membership (case-insensitive exact match against a list): `Group IN ["Sports", "News"]`
* Numeric comparison on the channel number: `Chno = 5`, `Chno != 5`, `Chno > 100`, `Chno >= 100`, `Chno < 200`, `Chno <= 200`
* Numeric comparison on the detected quality tier: `Quality >= 3` <br>
  The tier is derived from quality tokens in the caption: `5` = 4K/UHD/2160p, `4` = QHD/1440p, `3` = FHD/1080p,
  `2` = HD/720p, `1` = SD/480p/576p, `0` = no recognized quality token.
* Numeric comparison on the release year: `Year >= 2020`, `Year = 2024`, `Year < 2000` <br>
  `Year` is the release year (`1870` to `2100`): for movies the year the input states (Xtream `year`, media server or
  NFO `year`) when present, otherwise the year of the stream's release date (VOD details, series, or episodes). Live
  channels and items without a known year never match a numeric comparison, so select them with `Year IS EMPTY`;
  `Year IS NOT EMPTY` matches items with a known year.
* Numeric comparison on the IMDb rating: `Rating = 8`, `Rating != 8`, `Rating > 6`, `Rating >= 6.5`, `Rating < 5`,
  `Rating <= 5.5` <br>
  `Rating` is the effective rating from `0` to `10` with one fraction digit. An unrated item never matches a numeric
  comparison, so select it with `Rating IS EMPTY`. `Rating IS NOT EMPTY` matches rated items.
* Numeric comparison on the IMDb vote count: `Votes >= 5000`, `Votes < 100` <br>
  `Votes` is the raw IMDb vote count. An item without a known vote count never matches a numeric comparison, so
  select it with `Votes IS EMPTY`; `Votes IS NOT EMPTY` matches items with a known count.
  Series use the series rating, not episode ratings.
  `Votes` requires [`metadata_update.imdb`](metadata-update.md#5-imdb-ratings-imdb); `Rating` works without it (it is
  then the provider rating) and needs `metadata_update.imdb` only for IMDb-based ratings (`rating_source` `imdb`,
  `imdb_then_provider` or `imdb_then_tmdb_then_provider`).
  Examples: `Rating > 6`, `Rating >= 6.5 AND Votes >= 5000`, `Type = movie AND (Rating >= 7 OR Rating IS EMPTY)`.
* Filters don't have operator precedence, so please use parentheses
* You can apply Morgan’s Law `NOT (A) AND NOT (B)`is the same as `NOT( A OR B)`
* A filter is limited to about 10000 terms in total, counted over the whole expression including nested groups. Larger
  filters are rejected with an error naming the limit.
* Parentheses may nest up to 256 levels. Deeper nesting is rejected before the filter is parsed.
* A filter text is limited to 8 MB after templates are applied. Longer text is rejected before it is parsed.

> **Note:**
>
> * If you use special characters like `+ | [ ] ( )` inside the filter expression you must escape them correctly with
    backslashes.
> * When testing expressions externally, e.g. [regex101.com](https://regex101.com/), select the **Rust** flavor.
    > This helps avoid mismatches between development-time testing and Tuliprox runtime behavior.
>
> > **⚠️ Warning:** Filter expressions are evaluated using Rust-style regex behavior.
> Unsupported features such as lookarounds and backreferences are not available, so patterns copied from PCRE-based
> > tools may need adjustment.

#### Example Filter

```yaml
targets:
  - name: regional_mix
    filter: '((Group ~ "^DE.*") AND (NOT Title ~ ".*Shopping.*")) OR (Group ~ "^AU.*")'
    output:
      - type: m3u
```

This example keeps:

* entries from groups starting with `DE`, except titles containing `Shopping`
* all entries from groups starting with `AU`

#### Understanding filters without technical background

Think of a filter as a set of questions that Tuliprox asks about every channel. `Group = "Sports"` asks whether the
complete group name is `Sports`, while `Group != "Sports"` asks whether it is anything else. `CONTAINS` searches for a
piece of text, `STARTSWITH` checks the beginning, and `IS EMPTY` checks whether a value is missing. Join questions with
`AND` when all of them must be true, with `OR` when one is enough, and put `NOT` before a question to reverse it.
Parentheses make clear which questions belong together. Text values always use quotes: `Group = "EMPTY"` searches for
the literal group name `EMPTY`, whereas `EpgId = EMPTY` without quotes is the short form of `EpgId IS EMPTY` and checks
for a missing EPG ID. In practice, start with one simple question and add further conditions only when needed.

#### Target bouquet filter in the Web UI

The Source Editor provides an additional **Bouquets** row below a target's regular filter settings. The row shows
whether the target currently has no bouquet filter or summarizes the active mode and group count. Its action button
opens the bouquet editor as a full-size stacked view; use the back button to return to the unchanged target form.
The target shown in the title is informational because the editor always belongs to the target from which it was
opened.

The bouquet is an additional, target-specific group filter and supports two modes:

* **Whitelist** keeps only the selected groups.
* **Blacklist** removes the selected groups and keeps the others.

Live, VOD, and Series selections are independent. One cluster may intentionally have an empty selection while groups
remain selected in another cluster. If no group is selected in any cluster, the bouquet is unrestricted and the target
keeps all groups; a completely empty selection never means "publish an empty playlist". Saving or resetting the
bouquet takes effect during the next playlist update.

The available groups are read from the raw catalogs produced by playlist processing. A new installation or deleted
raw catalog therefore shows no available groups until a playlist update has completed. Missing catalogs and a missing
saved bouquet are normal states, not configuration errors.

##### Single channels

A whitelist can also name single channels, for example to publish a handful of channels of a large provider. Select the
channels in the Explorer, open the bulk panel and choose:

* **Publish only these**: the target publishes nothing else of this kind (live, video or series). Groups and channels
  chosen before are replaced.
* **Add to target**: the channels are published in addition to the chosen groups and channels.
* **Remove from target**: the channels are taken off the list. A channel stays published when its group is chosen.

Show an input in the Explorer to add channels that the target does not publish yet. The panel then asks for the target.
The bouquet editor lists the chosen channels and marks those that the input no longer has. They stay on the list, so
they return when the provider brings them back.

A channel is stored with its input and the ID that also identifies its overrides, not with its name. Renaming it or
moving it to another group does not matter. When several entries of an input share one ID, all of them are published.
The target `filter` still applies before the bouquet, so a channel that the filter removes is not published. The file
is in the directory `bouquets` of the configuration directory. Its name is the target name with a checksum, for example
`living_room--0123456789ab.yml`, so let Tuliprox create it:

```yaml
version: 2
target: living_room
mode: whitelist
groups:
  live:
    - News
  vod: null
  series: null
channels:
  provider:
    live:
      "1234": Example HD
```

A selection file that holds channels belongs to this version; older versions cannot read it. The name next to the ID
is only for reading. In `groups`, `null` publishes every group of the kind, also those that the provider adds later.
An empty list publishes no group, only the single channels.

Bouquet files are associated with the unique target name rather than the transient numeric target ID used by the Web
UI. Renaming a target through the Source Editor removes the bouquet stored under the old name; no bouquet is created or
moved under the new target name. Deleting a target removes its bouquet together with the target.

> **Update safety:** Tuliprox treats a completely empty input or target playlist as a failed refresh and retains the
> previously published data. This protects stable virtual IDs when a provider temporarily returns no data or a download
> fails. Consequently, an intentionally empty playlist is not persisted through a normal update.

---

### 3.2.3 `rename`

The `rename` block is a list of rename rules applied to selected fields.
Each rule performs regex-based search and replace using capture groups where needed.

#### Rename Parameters

| Parameter  | Type           | Required | Default | Technical Impact & Background                                                                                                                                                                    |
|:-----------|:---------------|:--------:|:--------|:-------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------|
| `field`    | Enum           |   Yes    |         | Field to transform, can be `group`, `title`, `name`, `caption` or `url`. This determines which part of the playlist entry Tuliprox rewrites before later stages such as sorting or final export. |
| `pattern`  | String (Regex) |   Yes    |         | Regular expression used to match the current value of the selected field. This enables structural normalization of inconsistent source naming schemes.                                           |
| `new_name` | String         |   Yes    |         | Replacement string. It can reference regex capture groups via `$1`, `$2`, and so on. This allows Tuliprox to preserve selected original content while reformatting labels.                       |

#### Rename Example

Example:

```yaml
rename:
  - field: group
    pattern: '^DE(.*)'
    new_name: '1. DE$1'
```

In above example, every group beginning with `DE` is renamed to start with `1.`, for example:

* `DE Sports` → `1. DE Sports`
* `DE Movies` → `1. DE Movies`

This can be useful for players that ignore provider order and perform their own alphabetical sorting.

> **Web UI:** The source editor target form has a Rename page with these rules as a table.
> You can add, edit, delete and reorder rules there and preview them on sample text while typing.
> Rules for fields that rename cannot change stay visible and are kept on save.
>
> **Note:** The effective value that `rename` sees depends on `processing_order`.
> If mapping runs before renaming, your rename pattern must match the already mapped value rather than the original
> source value.

---

### 3.2.4 `mapping`

The `mapping` block references a list of mapping identifiers (IDs) defined in your [mapping files](./mapping-dsl.md) (
default: `mapping.yml`).

```yaml
mapping:
  - map_cleanup
  - map_regional_groups
  - map_vod_enrichment
```

#### Mapping Parameters

| Parameter | Type            | Required | Default | Technical Impact & Background                                                                                                                                                                                                             |
|:----------|:----------------|:--------:|:--------|:------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------|
| `mapping` | List of Strings |    No    |         | Ordered list of mapping IDs to apply. Each referenced mapping can perform deep transformations on the playlist structure, metadata, grouping, or labels, making this one of the most powerful target-level processing stages in Tuliprox. |

To define a new mapping IDs see details in chapter [Mapper DSL & Logic](./mapping-dsl.md).

> **Web UI:** The source editor mapping page picks IDs from the loaded mappings and keeps the
> chosen order, since mappings run in list order. An ID that no longer exists stays listed,
> marked as unknown, and is kept on save. Without any loaded mappings, IDs stay free text.

---

### 3.2.5 `sort`

The `sort` block defines ordering rules for groups and channels.

> **Web UI:** The source editor edits `sort` on the target form's Sort page: `match_as_ascii`, the
> ordered rules with their target, field, order, natural flag, filter and sequence, all with a live
> check. A `strategy` plugin is shown read-only and kept on save.

It has the following top-level attributes:

* `match_as_ascii` *optional*, default `false`
* `rules`

#### Sort Parameters

| Parameter        | Type | Required | Default | Technical Impact & Background                                                                                                                                                                            |
|:-----------------|:-----|:--------:|:--------|:---------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------|
| `match_as_ascii` | Bool |    No    | `false` | If enabled, Tuliprox normalizes accented characters during sorting comparisons. This improves deterministic ordering across multilingual playlists without modifying the original visible channel names. |
| `rules`          | List |   Yes    |         | Ordered list of sort rules. Each rule is evaluated against the playlist after transformation, and directly shapes the browsing order clients see in the final target.                                    |

#### `rules`

Each sort rule supports the following entries:

| Parameter  | Type   | Required | Default | Technical Impact & Background                                                                                                                                                                                               |
|:-----------|:-------|:--------:|:--------|:----------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------|
| `target`   | Enum   |   Yes    |         | Defines whether the rule sorts `group` or `channel` entries. This changes whether Tuliprox reorders category containers or items within those categories.                                                                   |
| `field`    | String |   Yes    |         | Sort field. For `channel`: `title`, `name`, `caption`, `url`, or `quality` (detected quality tier, best used with `order: desc`). For `group`: `group`. This determines which final-state value Tuliprox uses for ordering. |
| `filter`   | String |   Yes    |         | Filter expression defining which entries the rule applies to. This makes it possible to sort only selected subsets of the playlist instead of the entire target uniformly.                                                  |
| `order`    | Enum   |   Yes    |         | `asc`, `desc`, or `none`. `none` preserves source order for matched entries and is useful when provider order should remain untouched.                                                                                      |
| `natural`  | Bool   |    No    | `false` | Natural sort: numbers embedded in values compare numerically instead of lexicographically, so `Channel 2` sorts before `Channel 10`. Applies to the rule's value and sequence capture comparisons.                          |
| `sequence` | List   |    No    |         | Ordered regex list used for index-based sorting. When present, Tuliprox prioritizes regex sequence position over `order`, enabling explicit semantic ordering such as quality tiers or curated group precedence.            |

> **Note:** Sort rules must be written with the configured `processing_order` in mind,
> because sorting operates on the transformed state that exists at that point in the pipeline.
>
> **Multi-field sorting:** rules are applied in the order they are declared. When a rule compares
> equal, the next rule decides — so a `channel` rule on `group` followed by one on `caption`
> produces group-then-caption ordering.

The Playlist Explorer can write a group order rule for you (`sequence` of anchored group names with
`filter: Type = live|vod|series`); see [Group order](playlist-overrides.md#125-group-order).

A saved channel order is applied after all of these rules, as the last step of the sort plan and
after the group order is computed, so moving a channel inside its group never moves the group.
Listed channels publish first in their saved order; channels without a saved entry keep the order
the rules above produced. The saved order lives in its own file per target
(`<config dir>/overrides/channel_order/<target>.yml`, percent-encoded like the override files) and
covers every cluster. See [Group order](playlist-overrides.md#125-group-order) in the Playlist
Explorer documentation for the file format and the REST endpoints.

#### Sort Example

```yaml
sort:
  match_as_ascii: false
  rules:
    - target: group
      order: asc
      filter: 'Group ~ ".*"'
      field: group
      sequence:
        - '^Freetv'
        - '^Shopping'
        - '^Entertainment'
        - '^Sunrise'
    - target: channel
      order: asc
      filter: 'Group ~ ".*"'
      field: title
      sequence:
        - '(?P<c1>.*?)\bUHD\b'
        - '(?P<c1>.*?)\bFHD\b'
        - '(?P<c1>.*?)\bHD\b'
        - '(?P<c1>.*?)\bSD\b'
```

**Named Capture Groups** in `sequence`

To sort by specific parts of a value, use named capture groups such as:

1. `c1`
2. `c2`
3. `c3`

> **Note:**
>
> * The numeric suffix defines priority. c1 > c2 > c3

This allows Tuliprox to perform structured multi-level sorting based on extracted fragments of a channel title or label.

In the example above:

* groups are ordered according to the explicit `sequence`
* Channels within the `Freetv` group are first sorted by `quality` (as matched by the regexp sequence), and then by the
  `captured prefix`.

---

### 3.2.6 `options`

Target-level `options` control behavior of the final playlist independent of output type.

```yaml
targets:
  - name: xc_m3u
    output:
      - type: xtream
        skip_live_direct_source: true
        skip_video_direct_source: true
      - type: m3u
      - type: strm
        directory: /tmp/kodi
      - type: hdhomerun
        username: hdhruser
        device: hdhr1
        use_output: xtream
    options:
      ignore_logo: false
      epg_output:
        clear_invalid_ids: false
        adopt_guide_id_case: true
        lowercase_ids: true
        lowercase_xmltv_display_names: false
      share_live_streams:
        hls: true
        mpeg_ts: true
      remove_duplicates: false
      deduplicate:
        match_by: caption
        keep: best_quality
        match_as_ascii: false
      failover_groups:
        enabled: true
```

#### Target Option Parameters

| Parameter                                  | Type | Required | Default | Technical Impact & Background                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                     |
|:-------------------------------------------|:-----|:--------:|:--------|:--------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------|
| `ignore_logo`                              | Bool | No       | `false` | Ignores `tvg-logo` and `tvg-logo-small` attributes. This reduces downstream device-side logo caching and can keep generated M3U playlists leaner for clients with limited storage or poor cache invalidation behavior.                                                                                                                                                                                                                                                                                                                                                                            |
| `share_live_streams.hls`                   | Bool | No       | `false` | Enables HLS live sharing for the new HLS cache proxy path. This is a configuration switch for the HLS cache feature and is independent from MPEG-TS stream sharing.                                                                                                                                                                                                                                                                                                                                                                                                                               |
| `share_live_streams.mpeg_ts`               | Bool | No       | `false` | Allows Tuliprox to share MPEG-TS live stream connections in reverse proxy mode. This can reduce upstream provider connection usage when multiple clients watch the same channel, but it increases memory usage per shared channel.                                                                                                                                                                                                                                                                                                                                                                |
| `remove_duplicates`                        | Bool | No       | `false` | Legacy pre-transform identity deduplication. It runs independently for each input before the F/R/M pipe and removes repeated source identities before mapping can emit additional items. The field remains supported for backward compatibility.                                                                                                                                                                                                                                                                                                                                                  |
| `deduplicate`                              | Map  | No       | -       | Post-merge, quality-aware content deduplication. See [Quality-Aware Deduplication](#quality-aware-deduplication-example).                                                                                                                                                                                                                                                                                                                                                                                                                                                                         |
| `epg_output.clear_invalid_ids`             | Bool | No       | `false` | Clears an EPG ID when it does not resolve to the processed EPG data. Playlist entries are never removed. Smart matching runs first, and IDs introduced or changed by later mappings are validated again before the `persist` filter.                                                                                                                                                                                                                                                                                                                                                              |
| `epg_output.adopt_guide_id_case`           | Bool | No       | `true`  | Rewrites a live channel EPG id that matches a guide channel only case-insensitively (for example `usa4k.us` against `<channel id="USA4K.us">`) to the guide's exact spelling, so the M3U `tvg-id`, Xtream `epg_channel_id`, XMLTV `<channel id>` and EPG API lookups use the same id. Set `false` to keep the playlist's original spelling. Changing this option requires a full target refresh.                                                                                                                                                                                                  |
| `epg_output.lowercase_ids`                 | Bool | No       | `false` | Canonicalizes visible technical EPG IDs with ASCII lowercase across M3U `tvg-id`, Xtream `epg_channel_id`, XMLTV channel/programme references, and EPG API responses. Changing this option requires a full target refresh.                                                                                                                                                                                                                                                                                                                                                                        |
| `epg_output.lowercase_xmltv_display_names` | Bool | No       | `false` | Applies Unicode lowercase exclusively to XMLTV `<display-name>` values during serialization. Playlist names, Xtream names, programme titles, and programme descriptions remain unchanged; persisted target data does not require rebuilding.                                                                                                                                                                                                                                                                                                                                                      |
| `failover_groups`                          | Map  | No       | -       | Turns failover groups on for this target (`enabled`) and overrides single global settings of `config.yml` `failover_groups`. See [Failover Groups & Stream Failover](./failover-groups.md).                                                                                                                                                                                                                                                                                                                                                                                                       |
| `force_redirect`                           | Bool | No       | `false` | Optional redirect-related behavior switch. This influences how Tuliprox serves final stream delivery where redirect-style output handling is required by the deployment model.                                                                                                                                                                                                                                                                                                                                                                                                                    |

> **Shared HLS:** `share_live_streams.hls` requires `reverse_proxy.hls_cache` in `config.yml`.
> Start with [Shared HLS Sessions](./shared-hls-sessions.md) for the feature overview and
> [Shared HLS Configuration](./shared-hls-configuration.md) for the full setup checklist.
>
> Use the object form shown above. The old boolean style `share_live_streams: true` is not valid for this configuration,
> because HLS sharing and MPEG-TS sharing are independent switches.
>
> **⚠️ Warning:** When `share_live_streams.mpeg_ts` is enabled, each shared channel consumes at least **12 MB** of memory,
> regardless of the number of connected clients.
> If the reverse-proxy buffer size is increased above `1024`, memory usage increases accordingly.
> Example: with a buffer size of `2048`, each shared channel consumes at least **24 MB**.

#### Quality-Aware Deduplication Example

> **Web UI:** The source editor edits `options.deduplicate` on the target form's Options page, with
> an on/off switch, `match_by`, `keep` and `match_as_ascii`. A saved `plugin:<id>` keep stays offered.

`deduplicate` runs after all inputs have been transformed and merged, so mappings affect the comparison. Channels
whose match value is identical after stripping quality tokens (`4K`, `UHD`, `2160p`, `QHD`, `1440p`, `FHD`, `1080p`,
`HD`, `720p`, `SD`, `480p`, `576p`) collapse to one entry. Sub-keys:

* `match_by`: `caption` (default), `name`, `title`, `tmdb` or `tmdb_then_caption`.
  * `caption`, `name` and `title` match per cluster across all groups.
  * `tmdb` matches movies and series by TMDB id, only within the same group. Live channels, episodes and items
    without a TMDB id are ignored (episodes carry the TMDB id of their series, so they are never matched by it).
  * `tmdb_then_caption` uses the TMDB id when the item has one and the caption otherwise, also only within the same
    group. Two films with the same title but different TMDB ids (remakes) stay separate. Episodes are never
    deduplicated in this mode either, because two episodes with the same title can belong to different series.
* `keep`: `best_quality` (default, ranked from the caption), `first`, or `plugin:<id>`.
* `match_as_ascii`: default `false`.

Ties keep the first occurrence. TMDB ids come from the provider or from the background metadata resolution, so an
id found by the resolution is used from the next update on.

Keep only the best-quality copy of every channel, collapsing entries like `News HD`, `News FHD`, and `NEWS [4K]`
into the single `NEWS [4K]` entry:

```yaml
targets:
  - name: clean_target
    filter: 'Group ~ ".*"'
    options:
      deduplicate:
        match_by: caption      # caption (default) | name | title | tmdb | tmdb_then_caption
        keep: best_quality     # best_quality (default) | first
        match_as_ascii: false  # true: "Café HD" matches "Cafe FHD"
    output:
      - type: m3u
```

* Matching compares the selected field with quality tokens stripped and remaining words lowercased,
  so unrelated channels never collapse.
* `keep: first` keeps the first occurrence in playlist order instead of the highest quality tier
  (useful when provider ordering already encodes your preference).
* Deduplication runs after group merging and before sorting; groups left empty are removed.

#### EPG Output Normalization

`epg_output` applies to the entire target so every output format uses the same EPG identity space. The two
lowercase options default to `false`. `adopt_guide_id_case` defaults to `true`, so even when every option is omitted,
a live channel id that matches a guide channel only case-insensitively is rewritten to the guide id's exact casing.

```yaml
targets:
  - name: sample_target
    options:
      epg_output:
        lowercase_ids: true
        lowercase_xmltv_display_names: true
    output:
      - type: m3u
      - type: xtream
```

With both options enabled, neutral input values such as `Example.Channel` and `Sample Network` produce a canonical
technical ID of `example.channel` and the following XMLTV output:

```xml
<channel id="example.channel">
  <display-name>sample network</display-name>
</channel>
<programme channel="example.channel">
  <title>Example Programme</title>
</programme>
```

`lowercase_ids` uses ASCII lowercase for technical identifiers. Non-ASCII characters in those IDs remain unchanged.
The canonical visible ID is used consistently for M3U `tvg-id`, Xtream `epg_channel_id`, XMLTV `<channel id>` and
`<programme channel>`, and Short EPG / Stream EPG responses. Target EPG database keys and API lookup keys use the same
target output casing: source case is preserved while the option is disabled, and ASCII lowercase is used after the
option is enabled and the target is refreshed. This keeps existing mixed-case target databases compatible while the
two XMLTV attributes continue to use exactly the same visible value.

`lowercase_xmltv_display_names` uses Unicode lowercase only while serializing XMLTV `<display-name>` values. It takes
effect for subsequent XMLTV responses and normally does not require rebuilding persisted target data. It does not
change playlist or Xtream names, programme titles or descriptions, input data, parser values, caches, or Smart Match
behavior.

Changing `lowercase_ids` requires a full target refresh so persisted playlist and EPG artifacts use the same visible
IDs; a configuration hot reload alone is insufficient. Clients may need to re-index their EPG data once after the
visible IDs change.

---

### Target-wide curation (`curation`)

Curation is operator-configured discovery over content already available in this target. It neither imports new playback
sources nor uses personal watch history, progress, OAuth or recommendations. TMDB Trending works without a Trakt Client ID.
Legacy [`output[].trakt`](#trakt-object-in-xtream-output) remains supported; existing configurations need no migration.

Start with `catalog_selection: full` to retain the ordinary catalog and add Xtream categories for locally available matches:

```yaml
# A target under sources[].targets, linked to your authorized movie/TV inputs.
name: discovery
curation:
  catalog_selection: full
  include_xtream_base_categories: true
  tmdb:
    api:
      access_token: "${env:TMDB_READ_ACCESS_TOKEN}"
    trending:
      - kind: movie
        time_window: week
        limit: 100
        category_name: TMDB Weekly Movies
      - kind: tv
        time_window: day
        limit: 100
        category_name: TMDB Daily TV
output:
  - type: xtream
  - type: m3u
    filename: discovery.m3u
```

Obtain your application's **API Read Access Token** from [TMDB API settings](https://www.themoviedb.org/settings/api).
Configure the raw token without a `Bearer` prefix, preferably through an environment variable. It is sent as a sensitive
Authorization header, never as a query parameter. There is no bundled discovery token, `api_key` alias, configurable TMDB
origin, or fallback to `metadata_update.tmdb`. Discovery credentials and enablement are independent of metadata enrichment.
Missing/blank credentials or values that cannot form an HTTP header leave configuration readable but make an enabled
selector unavailable without a request. Rejected/expired credentials also fail the refresh, rather than yielding an empty feed.

#### Curation policy and source parameters

| Parameter | Default | Meaning |
| --- | --- | --- |
| `enabled` | `true` | Enables the whole curation block. |
| `catalog_selection` | `full` | `full` retains the eligible catalog; `curated` keeps the union of selected VOD/series subjects and series children, plus Live. |
| `include_xtream_base_categories` | `true` | Includes ordinary VOD/Series groups in Xtream alongside projections. Does not affect Live or M3U/STRM grouping. |
| `trakt` | absent | Optional source with `enabled`, `api`, `lists`, `charts`; reuses the [Trakt selector parameters](#trakt-parameters). |
| `tmdb` | absent | Optional TMDB Trending source. |
| `trakt.enabled`, `tmdb.enabled` | `true` | Disabled sources make no requests and contribute no required selectors. |
| `tmdb.api.access_token` | empty | Explicit TMDB application Read Access Token, required for an active fetch. |
| `tmdb.trending` | `[]` | Configured Trending selectors. Each active entry is required. |
| `tmdb.trending[].kind` | required | `movie` or `tv`; no mixed/person endpoint. |
| `tmdb.trending[].time_window` | required | `day` or `week`. |
| `tmdb.trending[].limit` | `100` | Integer **1..=500**: up to this many unique remote references, before local matching. |
| `tmdb.trending[].create_xtream_category` | `true` | Projects a category in Xtream; false makes the selector selection-only. |
| `tmdb.trending[].category_name` | absent | Nonblank name required for an active projection; retained but unused for selection-only entries. |

There is one catalog policy per target, not one per provider or output. `curation.trakt` does not accept its own
`catalog_selection` or `include_xtream_base_categories`. An active projection, or suppression of Xtream base categories,
requires an Xtream output. Projection names involving TMDB must be unique within each media cluster after trimming,
lowercasing and accent removal, including overlaps with Trakt selectors. A Trakt `both` list reserves both clusters;
selection-only and disabled sources reserve neither. Existing Trakt-only and ordinary base-group merging is unchanged.
Category names still participate in alias identity: renaming them does not promise stable virtual IDs.

An enabled non-default policy without active selectors is rejected. An all-default source-less block is a no-op.
Disabling the whole block preserves incomplete category/credential edits without executing them. Required enum fields
(`kind`, `time_window`), unknown-field checks and declaration ownership checks still apply to disabled drafts. `limit` must
remain an integer in range even when the target, block or source is disabled: null, zero, negatives, fractions, quoted
numbers and overflow are errors, not defaults or clamped values. Saving omits the default 100 and retains non-default limits.

#### Bounded discovery, matching and failure behavior

TMDB requests `/3/trending/movie/{day|week}` or `/3/trending/tv/{day|week}`, with `language=en-US&page=p`, sequentially
from page 1. Pagination is internal transport, not operator configuration. There is no remote `limit` parameter, Discover
filtering or details lookup. N counts unique **(movie/TV kind, positive TMDB ID)** references, not local titles, versions,
aliases or episodes. An unavailable local title still consumes a reference; Tuliprox does not keep searching for N matches.

Selection stops at the Nth unique reference, but the entire last response is read and validated, including duplicates and
the suffix beyond N. An invalid record anywhere fails the selector. Duplicates keep the first text and rank. Rank is the
observed row ordinal across actual page lengths, including duplicates, not an ordinal among unique IDs or a fixed page-size
calculation. No extra page is requested after N or a valid end. A valid end before N is also complete.

Each response must echo the requested page and have coherent totals. A short page alone is not an end. Totals may change;
the current page's last-page indication is used without assuming a remote snapshot. An empty response is valid only on
page 1 with zero results and total pages 0 or 1. A later empty page, or a later page with no new IDs (even the last page),
fails rather than publishing a partial prefix. This deliberately conservative rule can reject a legitimately overlapping
page. Trending pagination has empirical support; TMDB's public Trending references do not currently document the `page`
query parameter. If its behavior changes, these checks fail closed, not back to first-page discovery.

Internal guards are independent of `limit` and cannot be configured:

| Resource | Per request | Per TMDB selector | Shared TMDB acquisition batch per target/run |
| --- | --- | --- | --- |
| Admitted GET attempts | 1 | 32 | 128 |
| Absolute deadline | 15 seconds | 60 seconds | 180 seconds |
| Decoded bytes consumed | 1 MiB | 8 MiB | 32 MiB |

The dedicated configured HTTP profile preserves proxy/authentication, trusted CAs and connect timeout, but always verifies
TLS certificates and hostnames, even when `accept_insecure_ssl_certificates: true`. A TLS-inspecting proxy with an untrusted
certificate cannot complete TMDB discovery until valid CA trust is established. This exception does not change Trakt,
metadata or playback clients. The profile never follows redirects or replays requests. Client construction failures have
no unconfigured fallback. Attempts are counted before
sending, and consumed decoded bytes include duplicate/suffix rows and failed bodies; size detection may consume one extra
byte on failure, never on success. These are not TLS/compressed-byte or total-memory limits. Deadlines cover headers,
decoding and normalization, do not restart per page/chunk, and are checked before success. They bound TMDB acquisition,
not inputs, Trakt, local matching or the entire refresh. Acquisition finishes before local matching. There is no feed
cache or stale-feed fallback. A valid N may not fit these guards: needing another request or byte after exhaustion fails;
completing exactly at a request/byte boundary succeeds. Do not assume 100 references always require five pages or yield
100 matches.

Matching is exact by positive TMDB ID **and** movie/TV kind; there is no title/year fuzzy fallback for TMDB. Local items
without a matching ID are not selected. Distinct local subjects sharing an ID remain distinct; duplicate feed entries keep
the first rank. Day/week selectors keep independent ranks and memberships; their base selection is unioned by local
subject, not remote ID. Changing only the limit preserves surviving subject/alias identities when local UUID and category
name remain unchanged. Remote order applies within each projected category, without globally reordering the base catalog.
Existing target sorting and filters still apply afterwards. M3U and STRM consume selected ordinary entries, not the new
Xtream aliases; HDHomeRun follows its existing underlying output.

All enabled Trakt and TMDB selectors, including selection-only selectors, must complete before publication in **both**
`full` and `curated`. A timeout, resource exhaustion, unsuccessful status, malformed/inconsistent page, invalid ID/media
kind, lack of pagination progress or any redirect prevents changes to finalized target IDs, files, caches and watches. Successful sibling
feeds do not authorize partial publication. The first failed run publishes nothing; later failures retain prior artifacts.
`full` does not make configured discovery optional. Writers remain best-effort after successful curation admission; this
is not a cross-output storage transaction.

A valid initial empty page and a complete selection with **no local matches are successes**, not errors. In `curated`, either can clear
published VOD/Series while retaining eligible Live. This can happen when the library lacks trending titles or TMDB IDs.
Enrichment is separate: rebuild the target after IDs become available. Start with `full` if this narrowing is not intended.

#### Selection-only and mixed sources

M3U/STRM-only targets are supported by explicitly disabling Xtream projection:

```yaml
name: weekly-m3u
curation:
  catalog_selection: curated
  tmdb:
    api:
      access_token: "${env:TMDB_READ_ACCESS_TOKEN}"
    trending:
      - kind: movie
        time_window: week
        limit: 100
        create_xtream_category: false
output:
  - type: m3u
    filename: weekly.m3u
```

To combine sources, add a Trakt source inside the same `curation` block. For example:

```yaml
trakt:
  api:
    api_key: "${env:TRAKT_CLIENT_ID}"
  charts:
    - kind: movies
      chart: popular
      category_name: Trakt Popular Movies
      tmdb_only: true
```

Both providers read the same eligible pre-projection catalog. In `curated`, their selected subjects are unioned once for
normal outputs; each projected Xtream category retains its own memberships/rank. Either provider failing blocks the run.

#### Explicit migration and Source Editor

At most one non-null declaration surface is allowed: `target.curation` **or** legacy `output[].trakt`. Declaring both is
an error even if one is disabled, empty or uses only defaults. Null is equivalent to absence. There is no implicit merge,
precedence or automatic migration.

To migrate an existing Trakt target deliberately:

1. Move its whole-block `enabled`, `catalog_selection` and `include_xtream_base_categories` to `target.curation`.
2. Move its `api`, `lists` and `charts` into `curation.trakt`; leave this source enabled (the default).
3. Remove `output[].trakt`. Leave the rest of the output configuration in place.

This preserves the original policy, including a globally disabled block, and the legacy matching/category identity rules.
Equivalent canonical Trakt-only configurations keep their existing aliases/virtual IDs. Add TMDB only after deliberately
choosing the shared policy; all newly enabled selectors become required.

The new block is YAML-owned. Source Editor shows a read-only target summary, preserves the block when editing other
fields, and hides legacy Trakt controls on its connected outputs. Edit provider/policy settings in YAML; there is no TMDB
query-builder or migration wizard. Read/save/reload preserves configured meaning and ownership, not YAML formatting or
spelling of defaults/aliases. Backend validation still rejects conflicting declarations introduced by graph edits.

#### TMDB attribution and usage terms

The dashboard version card's **Credits** button displays an approved TMDB logo and the required notice:

> This product uses the TMDB API but is not endorsed or certified by TMDB.

The developer API is free for non-commercial use with attribution. Commercial deployments must assess TMDB's commercial
licensing requirements; configuring a token does not grant unrestricted commercial use or rights to playback content.
See the [TMDB FAQ](https://developer.themoviedb.org/docs/faq),
[branding guidance](https://www.themoviedb.org/about/logos-attribution) and
[commercial API information](https://www.themoviedb.org/api-for-business).

### 3.2.7 Output Formats (`output`)

A target can be exported to multiple formats simultaneously. The target-level filter, rename, mapping, and sort
logic are applied first, and each output then formats the result differently.

> **Note:** Output-specific filters are applied **after all transformations have completed**.
> Therefore, any filter inside an individual output block must refer to the **final playlist state**.

#### Output Block Parameters

Every output block contains at least:

| Parameter | Type   | Required | Default | Technical Impact & Background                                                                                                                                                                                                                                                       |
|:----------|:-------|:--------:|:--------|:------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------|
| `type`    | Enum   |   Yes    |         | Output format type. Supported: `xtream`, `m3u`, `strm`, `hdhomerun`, `plugin`, `subsonic`, `stremio`. Determines serialization and serving of the final playlist.                                                                                                                   |
| `filter`  | String |    No    |         | Optional output-level filter applied after all target transformations (not accepted for `subsonic` or `stremio` outputs; for `stremio`, configure `filter` on the paired `xtream` or `m3u` output). Derives specialized output subsets from the same target without duplicating it. |

**Specific Output Properties** are defined for each type:

### 1. Type `xtream`

```yaml
output:
  - type: xtream
    skip_live_direct_source: true
    skip_video_direct_source: true
    skip_series_direct_source: true
    update_strategy: instant
    trakt:
      enabled: true
      catalog_selection: curated
      include_xtream_base_categories: true
      api:
        # Despite the compatible field name, this value is the Trakt Client ID.
        api_key: "${env:TRAKT_CLIENT_ID}"
        version: "2"
        url: "https://api.trakt.tv"
        user_agent: "Mozilla/5.0"
      lists:
        - user: "gary"
          list_slug: "latest-tv"
          category_name: "Trending TV"
          create_xtream_category: true
          content_type: series
          fuzzy_match_threshold: 80
```

#### `xtream` Parameters

| Parameter                   | Type   | Required | Default   | Technical Impact & Background                                                                                                                                                                         |
|:----------------------------|:-------|:--------:|:----------|:------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------|
| `type`                      | Enum   |   Yes    |           | Must be `xtream`. Generates an Xtream-compatible API output backed by Tuliprox's processed data model.                                                                                                |
| `skip_live_direct_source`   | Bool   |    No    | `true`    | If `true`, Tuliprox ignores provider `direct_source` values for live content. This keeps playback under Tuliprox's delivery logic and avoids client behavior differences caused by bypass URLs.       |
| `skip_video_direct_source`  | Bool   |    No    | `true`    | If `true`, Tuliprox ignores provider `direct_source` values for movies/VOD. This improves consistency across clients that otherwise may bypass Tuliprox for video playback.                           |
| `skip_series_direct_source` | Bool   |    No    | `true`    | If `true`, Tuliprox ignores provider `direct_source` values for series entries. This ensures Tuliprox stays in control of series playback URL generation and proxy behavior.                          |
| `update_strategy`           | Enum   |    No    | `instant` | `instant` writes changes immediately, while `bundled` batches write operations. This directly trades off freshness versus disk I/O load during background metadata enrichment and output maintenance. |
| `trakt`                     | Object |    No    |           | Trakt.tv target-wide catalog selection and Xtream category-projection block.                                                                                                                          |
| `filter`                    | String |    No    |           | Optional output-level filter for the Xtream export only. Useful when the same target should expose different subsets to different output formats.                                                     |

> **Note:** IPTV players vary in how they resolve streams: some use the direct-source attribute, while others
> reconstruct URLs
> from server metadata. To ensure Tuliprox maintains control over the stream routing (Proxy/Redirect),
> the Direct Source Handling (skip_*_direct_source) attributes default to true.
>
> **⚠️ Warning:** Setting `skip_*_direct_source` to `false` forces the player to use the provider's original
`direct-source` URL.
> This effectively **bypasses Tuliprox**, which will disable internal features like connection tracking,
> IP masking, and failover logic for those streams.

#### `trakt` Object in Xtream Output

This is the compatible legacy declaration. For TMDB or combined sources use
[target-wide `curation`](#target-wide-curation-curation) instead; do not declare both surfaces on one target.

Trakt.tv is an online platform for tracking, organizing, and discovering movies and TV shows. Tuliprox evaluates every
configured list and chart against the target's merged, deduplicated VOD and series catalog. The resulting exact-entry
memberships can select the target-wide catalog and independently create compatibility alias categories in Xtream.

You can define a `Trakt` config like

```yaml
inputs:
  - name: my_xtream_input
    type: xtream
    options:
      resolve_series: false
      resolve_vod: false

sources:
  - inputs:
      - my_xtream_input
    targets:
      - name: iptv-trakt-example
        filter: 'Group ~ ".*"'
        output:
          - type: xtream
            skip_live_direct_source: true
            skip_video_direct_source: true
            skip_series_direct_source: true
            trakt:
              enabled: true
              catalog_selection: curated
              include_xtream_base_categories: true
              api:
                # Despite the compatible field name, this value is the Trakt Client ID.
                api_key: "${env:TRAKT_CLIENT_ID}"
                version: "2"
                url: "https://api.trakt.tv"
                user_agent: "Mozilla/5.0"
              lists:
                - user: "linaspurinis"
                  list_slug: "top-watched-movies-of-the-week"
                  category_name: "📈 Top Weekly Movies"
                  create_xtream_category: true
                  content_type: vod
                  fuzzy_match_threshold: 80
                - user: "garycrawfordgc"
                  list_slug: "latest-tv-shows"
                  create_xtream_category: false
                  content_type: series
                  fuzzy_match_threshold: 80
              charts:
                - kind: movies
                  chart: trending
                  category_name: "🔥 Trending Movies"
                  create_xtream_category: true
                  tmdb_only: true
                - kind: shows
                  chart: popular
                  category_name: "⭐ Popular Shows"
                  tmdb_only: true
```

This example selects one catalog for the target: all Live entries plus VOD/series roots selected by at least one Trakt
selector, including the selected series' episode closure. The first list and both charts also create named Xtream alias
categories. The second list is selection-only and therefore needs no `category_name`. M3U and STRM outputs on the same
target receive selected normal entries, never those Xtream aliases.

The serialized field remains `api.api_key` for configuration compatibility, but its value is the Client ID of your
Trakt API application and is sent in the `trakt-api-key` header. Tuliprox does not bundle a Client ID and never falls
back to another identity. Creating Trakt API applications currently requires active VIP membership. A `403 Forbidden`
response only means that Trakt denied the request; check both the configured Client ID and access to the requested
resource rather than assuming that every `403` proves a particular account state.

Every enabled list and chart is required for one refresh. A missing or invalid Client ID makes no request; credential,
transport, status, JSON, interrupted-pagination, or truncated-pagination failures stop that target before IDs, files,
caches, or watches are changed. A complete response with zero references, or with no local matches, remains successful.
With `catalog_selection: curated`, that complete result clears VOD/Series while preserving Live. A disabled block, or a
source-less block whose policies all use their defaults, remains a no-op. Input quality/force decisions are resolved
before this boundary: curation cannot make an unauthorized empty input publishable, and even force-authorized emptiness
waits for every required selector to complete. After a complete curation result enters publication, independent writer
failures retain the existing best-effort cross-output behavior and are reported as writer failures rather than as Trakt
source failures.

##### Trakt Parameters

| Parameter                         | Type    | Required    | Default                | Technical Impact & Background                                                                                               |
| :-------------------------------- | :------ | :---------: | :--------------------- | :-------------------------------------------------------------------------------------------------------------------------- |
| `enabled`                         | Bool    | No          | `true`                 | Enables Trakt curation. Disabled blocks may retain incomplete editor values without running selectors.                      |
| `catalog_selection`               | Enum    | No          | `full`                 | `full` keeps the complete eligible target catalog; `curated` keeps all Live plus selected VOD/Series and series children.   |
| `include_xtream_base_categories`  | Bool    | No          | `true`                 | Includes normal VOD/Series categories in Xtream independently of catalog selection and alias-category creation.             |
| `api.api_key`                     | String  | Yes         |                        | Compatible field containing the explicit Trakt Client ID, for example `${env:TRAKT_CLIENT_ID}`.                             |
| `api.version`                     | String  | No          | `"2"`                  | API version header value.                                                                                                   |
| `api.url`                         | String  | No          | `https://api.trakt.tv` | Base API URL for Trakt requests.                                                                                            |
| `api.user_agent`                  | String  | No          |                        | Optional `User-Agent` for Trakt requests.                                                                                   |
| `lists[].user`                    | String  | Yes         |                        | Trakt username owning the list.                                                                                             |
| `lists[].list_slug`               | String  | Yes         |                        | Trakt list slug within the user's namespace.                                                                                |
| `lists[].create_xtream_category`  | Bool    | No          | `true`                 | Creates a category-scoped Xtream alias projection. `false` keeps the list as a required selection-only selector.            |
| `lists[].category_name`           | String  | Conditional |                        | Required and non-blank only when `create_xtream_category` is `true`; a saved value is preserved while creation is disabled. |
| `lists[].content_type`            | Enum    | Yes         |                        | `vod`, `series`, or `both`; direct matching uses VOD/series roots, never episode titles.                                    |
| `lists[].tmdb_only`               | Bool    | No          | `false`                | Accepts only exact TMDB-id matches, disabling title/year fuzzy fallback.                                                    |
| `lists[].fuzzy_match_threshold`   | Integer | No          |                        | Fuzzy title-match threshold when `tmdb_only` is not enabled.                                                                |
| `charts[]`                        | List    | No          | `[]`                   | Public, non-OAuth Trakt chart definitions.                                                                                  |
| `charts[].kind`                   | Enum    | Yes         |                        | `movies` or `shows`; the documented singular/VOD/series aliases remain accepted.                                            |
| `charts[].chart`                  | Enum    | Yes         |                        | Public chart; currently `trending` or `popular`.                                                                            |
| `charts[].create_xtream_category` | Bool    | No          | `true`                 | Creates the chart's named Xtream alias; `false` leaves it as a required selection-only selector.                            |
| `charts[].category_name`          | String  | Conditional |                        | Required and non-blank only when `create_xtream_category` is `true`.                                                        |
| `charts[].tmdb_only`              | Bool    | No          | `false`                | Accepts only exact TMDB-id matches.                                                                                         |
| `charts[].fuzzy_match_threshold`  | Integer | No          |                        | Fuzzy title-match threshold when `tmdb_only` is not enabled.                                                                |

Existing configurations omit all three new policy controls and therefore retain Case A behavior: `full` catalog,
Xtream base categories, and one category for every configured selector. Filters at `filter.persist` and inside output
blocks run on their concrete post-projection appearance; they can hide an appearance but cannot reintroduce a subject
that was absent from the eligible catalog.

The `charts[]` MVP intentionally supports only public, non-OAuth Trakt charts. User-specific recommendations and
account-scoped history feeds are not fetched by this block.

### 2. Type `m3u`

```yaml
output:
  - type: m3u
    filename: custom_playlist.m3u
    include_type_in_url: false
    mask_redirect_url: false
    filter: 'Type = live'
```

#### `m3u` Parameters

| Parameter             | Type   | Required | Default | Technical Impact & Background                                                                                                                                                                                                                               |
|:----------------------|:-------|:--------:|:--------|:------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------|
| `type`                | Enum   |   Yes    |         | Must be `m3u`. Generates a traditional playlist file suitable for IPTV players and related clients.                                                                                                                                                         |
| `filename`            | String |    No    |         | Optional custom output filename. This affects how Tuliprox writes or exposes the generated playlist artifact.                                                                                                                                               |
| `include_type_in_url` | Bool   |    No    | `false` | If enabled, Tuliprox adds the stream type (`live`, `movie`, `series`) into generated stream URLs. This can improve downstream routing clarity and compatibility with clients that distinguish path structure by media type.                                 |
| `mask_redirect_url`   | Bool   |    No    | `false` | If enabled, Tuliprox uses URLs from `api-proxy.yml` for users operating in `redirect` proxy mode. This is important for multi-provider failover or cycling setups where exposing the provider URL directly would bypass Tuliprox's routing logic too early. |
| `filter`              | String |    No    |         | Optional M3U-only post-transformation filter. This allows M3U consumers to receive a narrower subset than other output formats derived from the same target.                                                                                                |

> **Note:** `mask_redirect_url` should be enabled if you use multiple providers and want Tuliprox to preserve
> redirect-mode
> routing and cycling behavior without exposing the direct upstream endpoint in the initial playlist URL.

#### M3U Catchup & Archive Support

Tuliprox preserves the following catchup and archive attributes when it imports and exports M3U playlists:

* `catchup`
* `catchup-days`
* `catchup-source`
* `catchup-time`
* `catchup-correction`
* `catchup-type`
* unknown attributes whose names start with `catchup-`

When an output keeps direct provider URLs, the catchup metadata is written unchanged. For reverse-proxied outputs,
Tuliprox replaces supported provider templates with authenticated local URLs. The provider URL and its credentials are
not included in the generated catchup URL.

The template modes `default`, `append`, `shift`, `xc`, `fs`, and `vod` are supported. An unknown mode can still be
proxied when it supplies an explicit source template. Without a usable template, Tuliprox preserves the metadata but
cannot create a local catchup URL.

Native Flussonic playback is available for both HLS and MPEG-TS:

* HLS uses `.m3u8` archive, relative-timeshift, and absolute-timeshift paths.
* MPEG-TS uses absolute-timeshift `.ts` paths.
* Flat archive requests generated by TiviMate and nested Flussonic archive paths are accepted.
* A live item with a `timeshift` value but no catchup block is treated as Flussonic-style catchup.

For HLS archives, Tuliprox carries the archive start parameter into same-origin child playlists when the child does not
already contain one. It does not add archive parameters to media segments, encryption keys, or initialization files.

When API server information is available, the generated `#EXTM3U` header contains `url-tvg` and `x-tvg-url`. Both point
to the authenticated Tuliprox XMLTV endpoint for the playlist user; a provider-supplied `url-tvg` value is not forwarded.

Tuliprox also reads a per-channel `#EXTVLCOPT:http-user-agent` directive. It writes the directive back when the output
contains the direct provider URL. For rewritten URLs, the value is kept internal and applied to the upstream HLS or
MPEG-TS request instead of being exposed in the playlist. Disabling the `User-Agent` header through the reverse-proxy
header settings takes precedence.

### 3. Type `strm`

```yaml
output:
  - type: strm
    directory: /media/strm
    username: local_user
    style: jellyfin
    flat: true
    cleanup: false
    underscore_whitespace: false
    add_quality_to_filename: true
    use_metadata: false
    strm_props:
      - "#KODIPROP:seekable=true"
      - "#KODIPROP:inputstream=inputstream.ffmpeg"
    filter: 'Type = vod'
```

Generates local `.strm` files for Emby, Jellyfin, or Kodi-based library ingestion.

> **Upgrade note:** `style: plex` is no longer supported. Existing STRM targets must switch to `kodi`,
> `emby`, or `jellyfin`, for example `style: plex` -> `style: jellyfin`. For Plex use cases, use the
> `hdhomerun` integration instead. Leaving `style: plex` in the configuration will fail validation.

STRM resolve links are bound to the credentials of the configured user. They stop working after a password change or a
user rename; run the STRM update again. This also applies once to all links written by a version without this binding.
The links are signed with `reverse_proxy.rewrite_secret`. Set a stable 32-character hex value: without a valid one,
tuliprox uses a random key per process and the written links break on every restart.

#### `strm` Parameters

| Parameter                 | Type   | Required | Default | Technical Impact & Background                                                                                                                                                                                                             |
|:--------------------------|:-------|:--------:|:--------|:------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------|
| `type`                    | Enum   |   Yes    |         | Must be `strm`. Generates filesystem-based `.strm` references instead of a network playlist format.                                                                                                                                       |
| `directory`               | String |   Yes    |         | Target directory where `.strm` files are written. This is the root Tuliprox manages for exported media stubs and must be chosen carefully to avoid overlap with real media directories.                                                   |
| `username`                | String |    No    |         | Optional username context used when generating stream references. This affects which user-specific URL or access context Tuliprox embeds into the exported `.strm` files.                                                                 |
| `underscore_whitespace`   | Bool   |    No    | `false` | Replaces whitespace with `_` in paths and filenames. This improves compatibility with environments or scrapers that prefer filesystem-safe, normalized naming.                                                                            |
| `cleanup`                 | Bool   |    No    | `false` | If enabled, Tuliprox removes orphaned output files from the STRM directory. This keeps the export directory synchronized with the target, but can delete files if the directory points to an existing media folder.                       |
| `style`                   | Enum   |   Yes    |         | Naming convention for the output structure. Supported values: `kodi`, `emby`, `jellyfin`. This affects scraper compatibility and how downstream media servers identify titles.                                                            |
| `flat`                    | Bool   |    No    | `false` | If enabled, Tuliprox creates a flatter directory structure. This changes how categories and group information are represented on disk and can simplify some media-server imports.                                                         |
| `strm_props`              | List   |    No    |         | Stream property lines inserted into `.strm` files, mainly for Kodi player behavior. This allows low-level playback hints to be embedded directly into generated files.                                                                    |
| `add_quality_to_filename` | Bool   |    No    | `false` | Appends detected media quality tags such as `[1080p 4K HEVC HDR]` to the filename. This improves visibility in library UIs but depends on prior probing/enrichment data being available.                                                  |
| `use_metadata`            | Bool   |    No    | `false` | Uses the media metadata name for STRM filenames and folders. By default, the target's processed title is used, so rename and mapping rules affect the generated paths. If metadata has no name, the processed title remains the fallback. |
| `filter`                  | String |    No    |         | Optional STRM-only output filter. Useful when only a subset of the target should be materialized as filesystem entries.                                                                                                                   |

#### Supported `style` Conventions

* **Kodi:** `Movie Name (Year) {tmdb=ID}/Movie Name (Year).strm`
* **Emby:** `Movie Name (Year) [tmdbid=ID]/Movie Name (Year).strm`
* **Jellyfin:** `Movie Name (Year) [tmdbid-ID]/Movie Name (Year).strm`

##### Kodi-Specific Behavior

If `style: kodi` is selected:

* `#KODIPROP:seekable=true|false` is added automatically
* if `strm_props` is not specified, Tuliprox additionally sets:
  * `#KODIPROP:inputstream=inputstream.ffmpeg`
  * `#KODIPROP:http-reconnect=true`

> **⚠️ Warning:** If `cleanup` is enabled, do **not** point `directory` at a real media library folder.
> Tuliprox may delete files that are no longer part of the generated target.

### 4. Type `hdhomerun`

```yaml
output:
  - type: hdhomerun
    device: hdhr1
    username: local_user
    use_output: xtream
```

This binds the target to a configured HDHomeRun virtual tuner device from `config.yml`.

#### `hdhomerun` Parameters

| Parameter    | Type   | Required | Default | Technical Impact & Background                                                                                                                                                                |
|:-------------|:-------|:--------:|:--------|:---------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------|
| `type`       | Enum   |   Yes    |         | Must be `hdhomerun`. Exposes the target through Tuliprox's HDHomeRun emulation layer for tuner-style discovery by clients such as Plex or Jellyfin.                                          |
| `device`     | String |   Yes    |         | Must match a device name defined in `config.yml`. This links the playlist target to a specific emulated tuner endpoint.                                                                      |
| `username`   | String |   Yes    |         | Must match a user from `api-proxy.yml`. This determines which account context, access restrictions, and connection limits apply when clients consume the lineup through the tuner interface. |
| `use_output` | Enum   |    No    |         | Selects whether the HDHomeRun stream URLs are based on `m3u` or `xtream` output behavior. This affects how playback URLs are generated and which delivery semantics back the tuner lineup.   |

---

### 5. Type `subsonic`

```yaml
output:
  - type: subsonic
```

The `subsonic` output is a marker with no settings. It writes no playlist file; the target run still processes
the target and persists its music catalog, which the music APIs serve per target. A target counts as having
music only when it carries a `subsonic` output and at least one music input (`music_library` or `music_radio`):
the Subsonic `/rest` API, the Web UI music API, and both radio lists then serve the target's music, and stay
empty without the output. That gate alone does not switch on music browsing: `capabilities.music` and the
catalog endpoints additionally require catalog tracks, as provided by a `music_library` input. A
`music_radio`-only target supplies live radio stations, not catalog tracks, so browsing stays off until a
catalog exists.

The media fit is validated when the config loads:

* A `subsonic` output on a target without a `music_library` or `music_radio` input is an error, and a target
  takes at most one `subsonic` output.
* An IPTV output (`xtream`, `m3u`, `strm`, `hdhomerun`, `stremio`) on a target whose inputs are only `music_library`
  inputs is an error, so such a target takes only `subsonic` (and `plugin`) outputs. A `music_radio` input
  feeds IPTV outputs too (its stations are live channels), so a radio-only target may carry a `subsonic`
  output, IPTV outputs, or both.
* Plugin outputs fit every target, and mixed targets with both music and IPTV inputs may combine every output
  kind.
* In the source editor, an output block only connects to a target whose current inputs feed it. When the last
  fitting input is deleted or disconnected, the editor disconnects the output again (the block stays on the
  canvas) and shows a note about it.

---

### 6. Type `stremio`

```yaml
output:
  - type: xtream
  - type: stremio
    name: "Tuliprox Sport"
    stream_format: ts
```

The `stremio` output exposes the target as a standalone Stremio addon with its own `id` and
`name`. It writes no playlist file and reads its catalog from the paired `xtream` or `m3u`
output; playback uses the existing stream endpoints. A target takes at most one `stremio`
output, and a target whose inputs are only `music_library` inputs cannot carry one.

| Parameter | Type | Required | Default | Technical Impact & Background |
| :--- | :--- | :---: | :--- | :--- |
| `type` | Enum | Yes | | Must be `stremio`. |
| `name` | String | No | `Tuliprox <target>` | Display name of the addon in Stremio. |
| `description` | String | No | `Tuliprox target <target>` | Addon description shown in Stremio. |
| `logo` | String | No | | URL of the addon logo. |
| `stream_format` | Enum | No | `ts` | Live stream format: `ts` serves `.ts` live URLs and sets `behaviorHints.notWebReady: true`; `hls` serves `.m3u8` live URLs. Movies and series keep their original container extension. |
| `use_output` | Enum | No | `xtream` if present, else `m3u` | Backing output for the catalog: `xtream` or `m3u`. |

Users install the addon with a per-user token in the URL path; see
[Stremio Addon Output](./stremio.md) for the user setup, the addon URL, and the endpoints.

---

### 3.2.8 Favourites (`favourites`)

`favourites` lets you duplicate final transformed channels into dedicated favorite groups **after**
filtering, renaming, mapping, and other transformations are complete.

> **Web UI:** The source editor edits `favourites` on the target form's Favourites page: cluster,
> group, filter and `match_as_ascii` per entry, in list order.

```yaml
favourites:
  - cluster: series
    group: "My Favourites"
    filter: 'Name ~ "Cinema"'
    match_as_ascii: true
```

#### `favourites` Parameters

| Parameter        | Type   | Required | Default | Technical Impact & Background                                                                                                                                                                  |
|:-----------------|:-------|:--------:|:--------|:-----------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------|
| `cluster`        | String |    No    |         | Optional logical cluster, for example `series`. This influences how Tuliprox groups the duplicated entries internally for output generation.                                                   |
| `group`          | String |   Yes    |         | Name of the favorite group created in the final playlist. This adds a curated access path without removing the original group membership.                                                      |
| `filter`         | String |   Yes    |         | Filter expression selecting which final entries should be duplicated into the favorites group. This operates on the transformed end state rather than the original raw input.                  |
| `match_as_ascii` | Bool   |    No    | `false` | If enabled, Tuliprox normalizes accented characters during matching. This improves filter matching robustness across multilingual names while preserving the original visible title in output. |

---

### 3.2.9 Watch (`watch`)

For each target with a *unique name*, you can define watch entries. Each entry is a regex matched against final group
names and says which changes to report:

| `on` value      | Reported change                                                |
|:----------------|:---------------------------------------------------------------|
| `channels`      | Channels added to or removed from a matching group.            |
| `group_added`   | A matching group appeared that was not in the previous update. |
| `group_removed` | A group that matched in the previous update is gone.           |

An entry is either a plain string, which means `on: [channels]`, or a map with `pattern` and `on`:

```yaml
watch:
  # Short form: channel changes in all German sports groups.
  - "^DE Sport.*"
  # Report new 4K/UHD groups only.
  - pattern: "(?i)\\b(4K|UHD)\\b"
    on: [group_added]
  # Report every group that disappears.
  - pattern: ".*"
    on: [group_removed]
  # Event groups: appearing, disappearing and their channel changes.
  - pattern: "^Event.*|^PPV.*"
    on: [channels, group_added, group_removed]
```

The first update of a target only records the current state; changes are reported from the second update on. All
changes of one update arrive as a single `playlist.watch.changed` event.

A `playlist.watch.unmatched` warning is sent for entries that watch `channels` (without `group_added`) and match no
group. Entries waiting for a group to appear, or reporting only removals, never trigger it.

#### `watch` Parameters

| Parameter | Type           | Required | Default      | Technical Impact & Background                                         |
|:----------|:---------------|:--------:|:-------------|:----------------------------------------------------------------------|
| `pattern` | String (Regex) |   Yes    |              | Regex matched against final group names.                              |
| `on`      | List           |    No    | `[channels]` | Any of `channels`, `group_added`, `group_removed`. Must not be empty. |

> **Note:** `watch` is especially useful for monitoring premium groups, VOD collections,
> or unstable provider segments where additions and removals should generate operational alerts.
> **Processing order:** watch evaluation runs only after `persist_playlist` succeeds. If persistence fails, watch
> evaluation is skipped and no watch events are emitted for that target on that update.
