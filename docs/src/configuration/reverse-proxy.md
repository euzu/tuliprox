# 🌊 Reverse Proxy (Streaming, Caching & Rate Limits)

This section documents the `reverse_proxy:` block inside `config.yml`.
It is the most critical block for determining runtime behavior when Tuliprox actively proxies video streams
to clients (Reverse Proxy Mode), rather than just redirecting them.

It manages how Tuliprox establishes upstream connections, buffers video frames, handles sudden client disconnects,
and caches static resources like EPG images and channel logos.

It also contains the optional telemetry pipeline for stream reliability analysis:

* `stream_history` stores raw stream lifecycle events on disk.
* `qos_aggregation` periodically condenses those raw events into compact QoS snapshots.
* The Web UI can then inspect both the raw history view and the aggregated QoS summaries.

## Read This First: Connection Handling Handbook

The `reverse_proxy.stream` block now interacts with a broader connection-handling model:

* user limits
* soft connections
* priorities
* admission strategies
* grace periods
* HLS and catchup sessions
* shared streams
* provider-side preemption

If you want to understand why a stream starts, waits, gets reused, gets preempted, or is rejected, read these pages first:

* [Connection Handling](./connection-handling.md)
* [Connection Handling: Priorities, Soft Connections and Preemption](./connection-handling-priorities-and-preemption.md)
* [Connection Handling: Sessions, HLS, Catchup and Reconnects](./connection-handling-sessions-and-reconnects.md)
* [Connection Handling: Failures and User-Visible Behavior](./connection-handling-failures-and-user-visible-behavior.md)

## Top-level entries

```yaml
reverse_proxy:
  resource_rewrite_disabled: false
  rewrite_secret: A1B2C3D4E5F60718293A4B5C6D7E8F90
  trusted_proxies:
  stream:
  cache:
  hls_cache:
  rate_limit:
  disabled_header:
  resource_retry:
  geoip:
  stream_history:
  qos_aggregation:
```

> **Note:** Reverse Proxy mode can be activated for each user individually.

### General Parameters

| Parameter | Type | Default | Technical Impact & Background |
| :--- | :--- | :--- | :--- |
| `resource_rewrite_disabled` | Bool | `false` | Normally, Tuliprox rewrites image URLs in playlists to point to itself (e.g., `http://tuliprox:8901/resource/...`). If set to `true`, only provably public image URLs are kept; private destinations still use Tuliprox resource links so external clients can load them. Public images bypass local caching in this mode. |
| `rewrite_secret` | String | `""` | A 32-character hex string (16 bytes) used to sign resource, catch-up, and provider-resolve tokens. Required when rewrite is enabled; if omitted or invalid when `resource_rewrite_disabled: true`, Tuliprox falls back to a random per-process secret so tokens do not survive restarts. |
| `trusted_proxies` | List | unset | Networks or addresses of the reverse proxies in front of Tuliprox. Only forwarding headers from a trusted proxy count as the client address for access checks. See [Trusted Proxies](#trusted-proxies-trusted_proxies) below. |
| `stream_history` | Block | `null` | Optional stream telemetry block that persists raw connect/disconnect/startup-failure events to daily history files. |
| `qos_aggregation` | Block | `null` | Optional background worker that aggregates stream history into compact per-stream QoS snapshots. |
| `hls_origin_telemetry` | Block | `null` | Optional measurement of Shared HLS origin transfer quality, exposed at `GET /api/v1/hls/origin-telemetry`. See [Shared HLS Origin Telemetry](../operator/hls-origin-telemetry.md). |

**Internal destinations are never exposed through the resource route.** When resource rewriting is disabled, channel
logos, Xtream covers and backdrops, and EPG image links are classified before they are written into player output.
Only a provably public destination is handed to the client while `resource_rewrite_disabled: true`; a
destination on a private network or a name that cannot be resolved is replaced by an
authenticated `/resource/...` link, so the internal address never reaches the client. This holds in both modes, and it is
what makes images hosted on a local media server work without publishing their address. Destinations local to the Tuliprox
host — loopback, link-local (including cloud metadata endpoints) — are dropped from the output and refused by the resource
route, because they can only reach Tuliprox itself. The resource route checks that while the connection is built as well,
so a name cannot resolve to a public address during the check and to a local one afterwards.

**Player metadata follows the resource setting independently of stream redirects.** The `tvg-logo`, cover and backdrop
fields of M3U and Xtream output use Tuliprox links for private destinations even when stream URLs are redirected.
`mask_redirect_url` controls stream URLs; keep it enabled when clients should not see the original stream destination.

> **Note:** You can generate a random secret using:

```bash
openssl rand -hex 16
# or
node -e "console.log(require('crypto').randomBytes(16).toString('hex').toUpperCase())"
```

---

## Trusted Proxies (`trusted_proxies`)

Some checks trust the client address a request reports: per-user `network_access` rules (including the
GeoIP country check), `proxy_by_network`, the [failed sign-in throttle](./api-proxy.md#failed-sign-ins), signed
redirects with `bind_client_ip`, the request rate limiter (`rate_limit`), and the audit log. A client must not be able
to name its own address with `X-Forwarded-For` or `X-Real-IP`, so those headers only count from a peer that is a
trusted proxy:

* Without this setting, a peer is a trusted proxy when its address is local: loopback, private, or
  link-local.
* With this setting, a peer is a trusted proxy only when one of the listed networks contains it. A plain
  address trusts that single host (`/32` for IPv4, `/128` for IPv6). A set list replaces the local default:
  local addresses then count only when listed.
* From every other peer the headers are ignored and the connection address is the client. Tuliprox logs a
  warning, at most once per peer per hour, when such a peer sends forwarding headers with another address.

How the client is found behind a trusted proxy:

* With a list, `X-Forwarded-For` is read from the end: entries of listed proxies are skipped and the first
  other address is the client. When every entry is listed, the first entry is the client.
* Without a list, only the last entry of `X-Forwarded-For` counts. If it is local and other addresses stand
  before it, it can be a second proxy or an invented chain, so the client is unknown.
* If `X-Real-IP` and `X-Forwarded-For` name different clients, the client is unknown. An `X-Real-IP` with the
  address of a listed proxy is ignored. If there is no `X-Forwarded-For` either, the client is unknown.
* A header value that is not readable or not an address is not skipped: where it would name the client, the client
  is unknown.
* IPv4-mapped IPv6 addresses count as their IPv4 address.

For an unknown client `network_access` denies the request, no `proxy_by_network` rule matches, and the
sign-in throttle, `bind_client_ip` and `rate_limit` use the address of the proxy. Tuliprox logs a warning, at most
once per proxy per hour.

The proxy must set `X-Real-IP` itself or append the address it saw to `X-Forwarded-For`. A proxy that passes
the headers of the client on unchanged lets the client choose its address, and a proxy that sends no headers
is seen as the client itself.

### Example: local nginx

Nginx runs on the same host or in the same container network, so its address is local and would count
even without the list. Listing it keeps the behavior when the network changes:

```yaml
reverse_proxy:
  trusted_proxies:
    - "127.0.0.1"
    - "172.18.0.0/16"
```

### Example: two proxies in a row

A Cloudflare tunnel (`cloudflared`) sends to nginx, and nginx sends to Tuliprox. Both have local addresses.
Without the list the client is unknown, and users with `network_access` are denied. List both:

```yaml
reverse_proxy:
  trusted_proxies:
    - "172.18.0.2" # nginx
    - "172.18.0.3" # cloudflared
```

### Example: Cloudflare in front

Cloudflare connects from public edge addresses, so the local default does not trust it. List the current
Cloudflare IP ranges (IPv4 and IPv6):

```yaml
reverse_proxy:
  trusted_proxies:
    - "173.245.48.0/20"
    - "103.21.244.0/22"
    - "2400:cb00::/32"
    - "2606:4700::/32"
```

### Example: Cloudflare plus local nginx

Both proxies are listed. Nginx appends the Cloudflare edge address it saw, Cloudflare appends the client
address, so the chain read from the end skips the Cloudflare entry and lands on the client. The lists here are
shortened: enter all IPv4 and IPv6 ranges that Cloudflare publishes at <https://www.cloudflare.com/ips/>, in addition
to the address of nginx. With a missing range, clients that come through it are checked by the edge address:

```yaml
reverse_proxy:
  trusted_proxies:
    - "127.0.0.1"
    - "173.245.48.0/20"
    - "2400:cb00::/32"
```

Users with `network_access` or `proxy_by_network` behind a proxy with a public address must list that
proxy, or their clients are checked by the proxy address instead of their own.

### Web UI WebSockets behind a proxy

With Web UI authentication on, the login token guards `/ws` and `/ws/logs`, and the `Origin` of the upgrade
request is not checked.

With authentication off, a request with an `Origin` header is accepted when that origin matches one of these,
and is answered with `403` otherwise:

* the `Host` header,
* the first value of `X-Forwarded-Host`, only when the peer is a [trusted proxy](#trusted-proxies-trusted_proxies),
* an entry of `mcp.allowed_origins`.

A proxy that rewrites `Host` (nginx sends the upstream name unless told otherwise) has to keep the public host, or
send it in `X-Forwarded-Host` and be a trusted proxy. One of the two `Host` lines below is enough:

```nginx
location /ws {
    proxy_pass http://127.0.0.1:8901;
    proxy_http_version 1.1;
    proxy_set_header Upgrade $http_upgrade;
    proxy_set_header Connection "upgrade";
    proxy_set_header X-Forwarded-For $proxy_add_x_forwarded_for;
    proxy_set_header Host $http_host;
    proxy_set_header X-Forwarded-Host $http_host;
}
```

Use `$http_host` rather than `$host`: the `Origin` of the browser carries a port that is not the default one.
With a `web_ui.path`, put it in front of `/ws`.

---

## 1. Stream Management (`stream`)

This sub-block defines how Tuliprox maintains stream stability, buffers data, and handles HLS/Catchup session affinity.

Admission strategies in this block can optionally evict an existing stream after normal and soft user admission are already exhausted:

* `evict_user_same_ip_oldest`
* `evict_user_same_ip_latest`
* `evict_user_oldest`
* `evict_user_latest`
* `grace_instant_stream`
* `grace_hold_stream`

Order matters.

If you want same-IP eviction to be preferred, place the same-IP rule before the broader user-wide rule with the same oldest/latest policy.

Examples:

* valid: `evict_user_same_ip_oldest`, then `evict_user_oldest`
* invalid: `evict_user_oldest`, then `evict_user_same_ip_oldest`
* valid: `evict_user_same_ip_latest`, then `evict_user_latest`
* invalid: `evict_user_latest`, then `evict_user_same_ip_latest`

Several configuration details are easy to misread:

* An omitted `admission_strategies` key is **not** the same as an empty list. When the key is absent
  and `grace_period_millis > 0` (default `2000`), Tuliprox falls back to a single grace strategy selected
  by `grace_period_hold_stream` (`grace_hold_stream` when `true`, otherwise `grace_instant_stream`).
  Use `admission_strategies: []` to disable that fallback.
* `admission_strategies: []` disables only the user-admission fallback. Provider-side grace is still
  governed by `grace_period_millis`; set it to `0` if you want no grace or stream holding at all.
* A grace strategy listed before an eviction strategy is resolved first, but it does not make the later
  rules unreachable. If grace cannot be granted, the remaining strategies, including eviction, are still
  evaluated.

```yaml
reverse_proxy:
  stream:
    retry: true
    buffer:
      enabled: true
      size: 1024
      clusters: [live]
    throttle_kbps: 12500
    grace_period_millis: 2000
    grace_period_timeout_secs: 4
    grace_period_hold_stream: true
    hls_session_ttl_secs: 15
    catchup_session_ttl_secs: 45
    provider_affinity_ttl_secs: 120
    hls_wrap_media_playlist: true
    shared_burst_buffer_mb: 12
    shared_burst_secs: 10
    cleanup_queue_capacity: 4096
    recent_eviction_reentry_ttl_ms: 3000
    metrics_enabled: false
```

### Stream Parameters in Detail

| Parameter | Type | Default | Technical Impact & Background |
| :--- | :--- | :--- | :--- |
| `retry` | Bool | `true` | Retries connecting to the upstream provider during the initial stream open when the provider returns a transient failure or no usable stream. Once a stream has started, Tuliprox does not transparently replace that live upstream inside the same client response. |
| `buffer.enabled` | Bool | `false` | Enables an asynchronous ring-buffer in RAM between the provider download stream and the client upload stream. Necessary if the provider stream is faster than the consumer can process. |
| `buffer.size` | Int | `0` | The size of the buffer in *Chunks* (1 Chunk = 8192 Bytes). A value of `1024` equals approximately 8 Megabytes of RAM per active stream. |
| `buffer.max_bytes_mb` | Int | `5` | Byte-level backpressure cap of the buffer in Megabytes. The producer stops reading from the provider once this many bytes are queued for the client, regardless of chunk count. Increase for high-bitrate streams with slow consumers; decrease on memory-constrained hosts. |
| `buffer.clusters` | List | all | Clusters the ring buffer applies to: `live`, `vod`, `series`. Catch-up counts as VOD. When the key is absent, every cluster is buffered, as before. Streams outside the selection allocate no ring buffer and are piped directly; with `retry: true` they keep the open retry, only the buffer is skipped. An empty list buffers nothing; in the Web UI, removing the last selected cluster stores that empty list. A movie or episode served over HLS keeps its source cluster (VOD or series), and timeshift archive playback counts as catch-up (VOD). Example above limits the buffer to live, which saves RAM on VOD and series playback because clients buffer and seek those themselves. |
| `throttle_kbps` | Int | `0` | **Background:** Some players download VODs (Movies) at maximum line speed ("Bursting"). Providers often view this as abuse or scraping and will ban the IP. By throttling (e.g., to `12500` kbps), you force the download into a constant, inconspicuous flow. Supports units like `KB/s`, `MB/s`, `kbps`, `Mibps`. |
| `metrics_enabled` | Bool | `false` | **Monitoring:** If active, Tuliprox samples the live bandwidth (in kbps) and transferred bytes for every active reverse-proxied stream and pushes them via WebSockets to the Web UI. It adds a tiny bit of CPU overhead but is invaluable for debugging buffering issues. |
| `grace_period_millis` | Int | `2000` | The exact time window in ms where a temporary over-allocation is allowed (see notes on [The VLC Seek Problem](#the-vlc-seek-problem--grace-periods) for details). |
| `grace_period_timeout_secs` | Int | `4` | A hard timeout limit for overlapping "ghost sessions" to expire. |
| `shared_subscriber_idle_timeout_secs` | Int | `300` | How long a subscriber of a shared (multi-client) stream may consume no data before it is dropped. Lower values reclaim slots from stalled clients faster; higher values tolerate longer player pauses. |
| `grace_period_hold_stream` | Bool | `true` | Tuliprox artificially holds back video data to the client, waiting for grace check to finish, so it doesn't trigger provider prematurely. |
| `hls_session_ttl_secs` | Int | `15` | Keeps virtual provider slot open between HLS segment (`.ts`) requests to prevent provider bans for "Account Hopping". |
| `catchup_session_ttl_secs` | Int | `45` | Same session-holding principle applied to Archive/Catchup TV. See notes on section [Session TTLs for HLS & Catchup](#session-ttls-for-hls-m3u8--catchup) for details. |
| `provider_affinity_ttl_secs` | Int | `120` | How long a reconnect-capable playback (HLS, DASH, Catchup, VOD) keeps returning to its last provider account after the reconnect window has ended. It holds no connection slot and never causes a grace over-allocation. `0` ends the preference together with the reconnect window; the maximum is `86400`. See [Session TTLs for HLS & Catchup](#session-ttls-for-hls-m3u8--catchup). |
| `hls_wrap_media_playlist` | Bool | `true` | With the shared HLS cache off, a proxied live HLS entry request whose provider returns a media playlist is answered with a single-variant master playlist. The player then refreshes a sealed token URL instead of the entry URL, so the playback keeps its owner, lease and provider account when the client IP changes. Disable it for players that mishandle a master playlist. See [Playlist refreshes and client IP changes](#playlist-refreshes-and-client-ip-changes). |
| `shared_burst_buffer_mb` | Int | `12` | Minimum size (in MB) of the burst ring buffer and lag reserve for slow subscribers on shared live streams. A larger channel buffer can raise the ring size, and a single chunk larger than the ring is kept whole. See notes on section [Shared Live Streams](#shared-live-streams) for details. |
| `shared_burst_secs` | Int | `10` | Minimum seconds a new subscriber of a running shared live stream starts behind live, aligned to the newest keyframe arriving at least this many seconds ago. A fresh shared live MPEG-TS start and the first member of a failover group stream start at their first keyframe at once and pass the provider start-up burst to the player; only a member switch inside a running group keeps the live edge trim against this value. `0` sends the whole burst buffer to new subscribers and starts a group switch at its first keyframe. See [Shared Live Streams](#shared-live-streams). |
| `cleanup_queue_capacity` | Int | `4096` | Maximum number of concurrent cleanup permits available to active response bodies and shared subscribers. Must be at least `1`. If all permits remain held, new stream admission waits for a bounded interval and then returns `503 Service Unavailable` instead of growing memory without limit. |
| `recent_eviction_reentry_ttl_ms` | Int | `3000` | Time window after an eviction during which a retry of the evicted playback must not evict its replacement. The guard is scoped to the user, client address and channel, so unrelated clients are not blocked. Suppressed retries end quietly (no `user_connections_exhausted` video and no `ConnectionDenied` event), since they are not a real connection-limit refusal. Raise this for players with slow automatic retries; `0` disables the guard. The cumulative suppression count is exposed as `reentry_suppressed_total` in the server status (`GET /api/v1/status`). |

### 1.1 `retry` & `buffer` (Deep Dive)

Tuliprox handles streams differently based on these settings:

* **Option A:** Both `retry: false` and `buffer.enabled: false` ➔ The provider stream is piped directly to the client with  
  minimal overhead.
* **Option B:** `retry: true` retries transient failures while opening the provider stream. `buffer.enabled: true` adds  
  buffered streaming with a higher memory footprint.
* `buffer.clusters: [live]` limits Option B to live streams. VOD, series, and catch-up streams (catch-up counts as
  VOD) skip the ring buffer; shared live streams also use the configured buffer size only when live is selected.

Stream-type provider behavior:

* Plain TS live is socket/request-oriented. A new TS reconnect is a new provider allocation and may use another provider
  account if the selected account is unavailable.
* Initial stream-open retries may also rotate configured provider URLs/accounts when failover is enabled.
* HLS, DASH, VOD, series, and catchup are provider-affine after a session exists. Follow-up segment, seek, range, or  
  reopen requests must stay on the provider account pinned in that session; if that account is unavailable, Tuliprox  
  fails the follow-up instead of silently migrating it.
* `retry: false` disables stream-open retry/failover for stream requests.
* **DASH delivery scope:** DASH streams (`LiveDash`, `.mpd`) are delivered exclusively via HTTP redirect to the upstream
  provider. Tuliprox does not reverse-proxy or cache DASH segments. Even when reverse-proxy mode is active, DASH requests
  are not routed into the HLS proxy pipeline. DASH sessions retain provider-account affinity during reopen/refresh within
  `hls_session_ttl_secs`.

#### Ring-Buffer Calculation

`buffer.size` is defined in chunks of **8192 bytes (8 KB)**.

* A size of `1024` equals approx. **8 MB** of RAM per active stream.
* **Shared Streams Impact:** If `share_live_streams.mpeg_ts` is enabled, each channel consumes at least **12 MB** regardless of client count.
  Increasing `size` above 1024 (e.g., 2048) increases this to **24 MB** per shared channel.

### 1.2 `throttle_kbps`

Prevents provider bans by limiting "bursting" players. Supported units: `KB/s`, `MB/s`, `KiB/s`, `MiB/s`, `kbps`, `mbps`, `Mibps`.

**Reference Table for Throttling:**

| Resolution | Framerate | Bitrate (kbps) | Quality |
| :--- | :--- | :--- | :--- |
| 480p (854x480) | 30 fps | 819 – 2,457 | Low-Quality |
| 720p (1280x720) | 30 fps | 2,457 – 5,737 | HD-Streams |
| 1080p (1920x1080) | 30 fps | 5,737 – 12,288 | Full-HD |
| 4K (3840x2160) | 30 fps | 20,480 – 49,152 | Ultra-HD |

### 1.3 `grace_period` (The VLC Seek Problem)

If `max_connections` is > 0, seeking can trigger a 509/401 error because the old connection isn't closed yet.

* `grace_period_millis` (Default: `2000`): Grants a temporary over-allocation during switchover.
* `grace_period_timeout_secs` (Default: `4`): How long a grace grant lasts before a new one can be made.
* `grace_period_hold_stream`: If `true`, Tuliprox waits for the check to complete before sending data,
  preventing player timeouts on "exhausted" switches.

### 1.4 HLS & Catchup Session TTLs

HLS/Catchup clients connect and disconnect repeatedly. Tuliprox uses a **Virtual Reservation**
to maintain account affinity:

* **HLS (`15s`):** The real provider slot is only held during active requests.
  The reservation keeps the provider account stable between segment fetches.
* **Catchup (`45s`):** Keeps the reservation alive during seeking and reconnects.
* **Note:** Channel switches from the same client immediately take over the reservation, bypassing the TTL.

Important boundary:

* These TTLs are for HLS/catchup style session continuity.
* Plain TS live playback is socket-bound. A new TS socket is a separate playback attempt.
* VOD, series and local playback use logical session identities so size, range, seek and reopen requests can continue the
  same playback across sockets. A genuinely separate playback still consumes another connection or soft slot.
* A provider reservation becomes capacity-relevant only after Tuliprox forwards real media bytes. Manifests, HEAD
  requests, keys, maps and error responses do not confirm a provider slot lease.

### 1.5 Cleanup admission and overload behavior

Every admitted streaming response must own a terminal cleanup permit before it can publish user or provider state. The
permit follows the response body and releases the exact request when the body completes, is dropped without being
polled, or fails while streaming. Shared subscribers use the same ownership rule without reserving a second permit for
the same body.

`cleanup_queue_capacity` bounds how many of these cleanup owners may exist at once. If the queue remains saturated for
the admission deadline, Tuliprox rejects the new request with `503 Service Unavailable`; it does not admit an
unprotected stream. HLS origin-control cleanup has reserved capacity so ordinary body churn cannot prevent a provider
handle from being released. Changing the setting requires a server restart.

---

## 2. Resource Caching (`cache`)

Tuliprox maintains a local disk cache for channel logos, posters, and EPG images.
This reduces the load on provider servers and significantly speeds up playlist loading times for your clients.

```yaml
reverse_proxy:
  cache:
    enabled: true
    size: 1GB
    directory: ./cache
```

### Cache Parameter Details

| Parameter | Type | Default | Technical Impact |
| :--- | :--- | :--- | :--- |
| `enabled` | Bool | `false` | Global switch for resource caching. **Note:** Requires `resource_rewrite_disabled: false`. |
| `size` | Size | `1GB` | Maximum disk space allocation. Supported units: `KB`, `MB`, `GB`, `TB`. |
| `directory` | String | `./cache` | Storage location. Relative paths are resolved against the `storage_dir`. |

### Technical Background

* **LRU Logic:** Operates as a **Least Recently Used** cache. When the `size` limit is reached, Tuliprox automatically evicts
  the oldest/least accessed images to make room for new content.
* **Encryption:** Cached resources are indexed using a hash derived from the `rewrite_secret`.
  If the secret changes, the old cache becomes orphaned.
* **Client Delivery:** Instead of the client downloading directly from the provider, Tuliprox serves the local file,
  acting as a high-speed CDN for your media metadata.

---

## 2.1 HLS Cache (`hls_cache`)

This block configures the Live HLS cache proxy. It only defines operating parameters.
For an operator-friendly explanation, start with [Shared HLS Sessions](./shared-hls-sessions.md).
For the configuration reference, see [Shared HLS Configuration](./shared-hls-configuration.md).
For the shared session, access lease, and transient delivery state machines, see
[HLS Cache State Machines](./hls-cache-state-machine.md).

When all origin segments fail during pending startup or idle re-entry, disabling custom responses makes the HLS
fallback use the global `custom_stream_response.error_status` (default `502`). See
[Shared HLS Configuration](./shared-hls-configuration.md#optional-startup-modes) for startup recovery behavior.

The session and global byte limits cover committed objects, immutable revisions, and outstanding write reservations.
Staging and postprocessing grow their budgets before writing additional bytes. Committing an object consumes its own
reservation; capacity released by a completed or aborted write wakes deferred downloads. Both targeted reclamation
and periodic GC retire obsolete, unpinned revisions. See
[capacity diagnostics](./shared-hls-troubleshooting.md#symptom-downloads-wait-for-local-cache-capacity).

```yaml
reverse_proxy:
  hls_cache:
    cache_path: "/tmp/tuliprox/cache/hls"
    strip:
      mode: "segments"
      value: 0
    cache_duration: 300
    cache_bytes: "10GB"
    cache_bytes_per_session: "512MB"
    max_segments_prefetch: 6
    max_concurrent_segment_fetches_per_session: 2
    max_concurrent_segment_fetches_global: 64
    origin_manifest_timeout_ms: 3000
    min_origin_target_duration_secs: 0
    origin_segment_timeout_ms: auto
    session_idle_timeout: 300
    segment_repair:
      max_level: "off"
      apply_to_first_segments: 1
      max_parallel_repairs: 1
      postprocess_timeout_ms: 2000
      corrupt_segment_watchdog:
        mode: "off"
        max_parallel_jobs: 1
```

Short rolling origin playlists (one or two segments) are permitted only after the session evaluates its complete
configured manifest recovery burst. A suitable window with at least three segments takes priority. The resulting
permission belongs to the session's validated origin binding and epoch, and survives subsequent short manifests
and new access leases. Freshness refreshes share the existing singleflight; they do not themselves renew the burst.
Failed qualification also shares its retry receipt and backoff. A genuine origin revalidation requires a new
qualification. One warning per short-window qualification cites RFC 8216 section 6.2.2; larger available cache
windows, media readiness, lease validity, and resource retention rules still apply. See
[Shared HLS configuration](shared-hls-configuration.md#unstable-manifests).

### HLS Cache Parameter Details

| Parameter | Type | Default | Technical Impact |
| :--- | :--- | :--- | :--- |
| `cache_path` | Path | `/tmp/tuliprox/cache/hls` | Root directory for future HLS segment and MAP cache objects. |
| `strip.mode` | String | `segments` | Interprets `strip.value` as either a segment count (`segments`) or accumulated `#EXTINF` duration (`seconds`). |
| `strip.value` | Int | `0` | Initial tail holdback for the first rendered HLS view. |
| `cache_duration` | Seconds | `300` | Retention baseline for unprotected HLS cache objects. |
| `cache_bytes` | Byte size | `10GB` | Global HLS cache byte budget. |
| `cache_bytes_per_session` | Byte size | `512MB` | Per-session HLS cache byte budget. |
| `max_segments_prefetch` | Int | `6` | Maximum session-local segment prefetch queue depth. |
| `max_concurrent_segment_fetches_per_session` | Int | `2` | Maximum concurrent future segment fetches for one HLS session. |
| `max_concurrent_segment_fetches_global` | Int | `64` | Maximum concurrent future segment fetches across all HLS sessions. |
| `origin_manifest_timeout_ms` | Milliseconds | `3000` | Timeout for Origin manifest, Key and MAP fetches. |
| `origin_segment_timeout_ms` | `auto` or positive milliseconds | `auto` | Segment/Part timeout per attempt; AUTO uses the full shared-session target duration, or 10000 ms if missing/zero. |
| `initial_manifest_wait_timeout_secs` | Seconds | `90` | How long a client may wait for the initial manifest decision (session bootstrap window). Lower values fail unhealthy sessions faster; higher values tolerate slow providers. |
| `session_idle_timeout` | Seconds | `300` | Idle timeout before a future HLS cache session may be collected. |
| `segment_repair.max_level` | String | `off` | Maximum repair level allowed by the codec-aware MPEG-TS segment repair policy (`off`, `low`, `medium`, `high`). |
| `segment_repair.apply_to_first_segments` | Int | `1` | Number of visible TS objects checked per access-lease activation. |
| `segment_repair.max_parallel_repairs` | Int | `1` | Maximum concurrent repair jobs. Must not exceed `max_segments_prefetch` when repair is enabled. |
| `segment_repair.postprocess_timeout_ms` | Milliseconds | `2000` | Shared timeout for the complete segment post-processing chain, including repair and watchdog work. |
| `segment_repair.corrupt_segment_watchdog.mode` | String | `off` | Optional watchdog for residual TS packet-corrupt warnings after regular repair (`off`, `detect_only`, `sanitize`, `diagnostic`). |
| `segment_repair.corrupt_segment_watchdog.max_parallel_jobs` | Int | `1` | Maximum concurrent watchdog sanitize jobs. |

Supported byte-size units:

* `B`
* `KB`, `MB`, `GB`, `TB` as decimal 1000-based units
* `KiB`, `MiB`, `GiB`, `TiB` as binary 1024-based units
* no suffix means bytes

Important boundaries:

* `reverse_proxy.hls_cache` only prepares the global cache engine. A target must also set
  `options.share_live_streams.hls: true` in `source.yml` before generated HLS live entries use the shared HLS path.
* HLS cache retry behavior is fixed internally and is not user-configurable. Shared HLS origin-manifest retries cap an
  upstream `Retry-After` delay at half the last known target duration. When no target duration is available, the
  15-second fallback limits the delay to 7.5 seconds.
* Playback reserve uses a stable session media clock and completed segment deliveries. Removing old cache entries
  does not reset the playback position; missing segments, MAPs and keys still limit the usable reserve.
* A retryable manifest failure marks the origin as degraded on the first failed attempt. A bounded background owner
  reevaluates the remaining reserve and schedules the terminal transition independently of origin retries and client
  playlist polling. New origin progress invalidates the pending transition.
* A terminal video splice must commit before its safe splice deadline. After that deadline, a valid published lease
  receives an HTTP `200` finite `channel_unavailable` Custom Response on the same manifest URL, containing only prepared
  custom segments. This fallback needs no old cache segments and has a separate bounded commit budget that playlist
  polls cannot renew. Successful authorized custom-segment requests renew the lease and session activity independently
  of manifest polling after `ENDLIST`. Disabled, missing or invalid custom media can still produce an error response;
  concrete preparation failures such as `TargetDurationExceeded` retain their diagnostic reason.
* `reverse_proxy.rewrite_secret` must stay stable. It is used for future HLS `proxy_session_id` values and transient resource IDs.
* `session_idle_timeout` controls HLS cache access-lease validity and idle cleanup. It is independent from
  `reverse_proxy.stream.hls_session_ttl_secs`, which belongs to the non-cache HLS request continuity path.
* This block does not enable legacy resource caching; image/logo/EPG caching remains controlled by `reverse_proxy.cache`.

---

## 3. Rate Limiting (`rate_limit`)

This block implements an IP-based **Token-Bucket** rate limiter.
It protects your Tuliprox instance and upstream providers from DDoS attacks, malfunctioning scrapers,
or aggressive players by restricting the frequency of incoming HTTP requests.

```yaml
reverse_proxy:
  rate_limit:
    enabled: true
    period_millis: 500
    burst_size: 10
```

### Rate Limit Parameter Details

| Parameter | Type | Default | Technical Impact |
| :--- | :--- | :--- | :--- |
| `enabled` | Bool | `false` | Global switch for the rate limiting engine. |
| `period_millis` | Int | `500` | The refill rate. Defines how many milliseconds it takes to replenish exactly one request token. |
| `burst_size` | Int | `10` | The bucket capacity. Allows a client to send this many requests instantly before the rate limit kicks in. |

### Technical Background

* **Mechanism:** A client starts with a full "bucket" of `burst_size` tokens. Every request consumes one token.
  Once empty, the client must wait `period_millis` for a new token to be generated.
* **IP-Detection:** Tuliprox identifies clients using the same [Trusted Proxies](#trusted-proxies-trusted_proxies) check
  as the rest of the server. `X-Forwarded-For` and `X-Real-IP` are trusted only from a peer in `trusted_proxies` (or
  a local address when `trusted_proxies` is unset); headers from any other peer are ignored and the connection address
  is used instead. If a trusted proxy's headers do not identify a client, the limiter falls back to the proxy address.
* **Behavior:** When a client exceeds the limit, Tuliprox returns an `HTTP 429 (Too Many Requests)` status,
  protecting your CPU and provider bandwidth.

---

This block controls which HTTP headers Tuliprox removes before forwarding a client request to the upstream provider.
Stripping these headers is essential to prevent the provider from detecting proxy usage, internal IP addresses,
or specific player fingerprints.

```yaml
reverse_proxy:
  disabled_header:
    referer_header: true    # Removes 'Referer' (prevents leaking your Tuliprox URL/Domain)
    x_header: true          # Removes all 'X-*' headers (e.g., X-Forwarded-For, X-Real-IP)
    cloudflare_header: true # Removes 'CF-*' headers (hides Cloudflare origin details)
    custom_header:          # List of additional specific headers to be dropped
      - "X-Powered-By"
      - "my-custom-tracker"
```

### Header Stripping Parameter Details

| Parameter | Type | Default | Technical Impact |
| :--- | :--- | :--- | :--- |
| `referer_header` | Bool | `false` | Suppresses the source of the request. Prevents your Tuliprox instance from being logged at the provider. |
| `x_header` | Bool | `false` | **Critical:** Wildcard-strips all headers starting with `X-`. These are the most common indicators used for proxy detection. |
| `cloudflare_header` | Bool | `false` | Removes Cloudflare-specific headers. Essential if Tuliprox itself is running behind a Cloudflare proxy. |
| `custom_header` | List | `[]` | Manual blacklist for headers not covered by the automatic toggles above (e.g., vendor-specific trackers). |

> **Security Note:** Many providers analyze headers for "restreaming" patterns.
> Combining `x_header: true` with a neutral `user_agent` in your `source.yml` provides the best protection against account flags.

## 5. Resource Retries (`resource_retry`)

This block defines the shared retry behavior for outbound requests that use the standard retry policy.
It ensures transient network issues or temporary provider timeouts do not fail a request on the first error.

Image proxy fetches (logos, covers, EPG icons on the Web UI and player resource routes) do not use these same-URL
retries: they make one attempt per URL, fail after 15 seconds without a response, and run at most 6 concurrent
upstream fetches per host. Provider URL failover still applies. A failing image server therefore cannot hold a
client connection for minutes or receive a retry burst.

```yaml
reverse_proxy:
  resource_retry:
    max_attempts: 3
    backoff_millis: 250
    backoff_multiplier: 1.5
    failover_redirect_patterns:
      - "service-abuse"
```

### Resource Retry Parameter Details

| Parameter | Type | Default | Technical Impact |
| :--- | :--- | :--- | :--- |
| `max_attempts` | Int (u8) | `3` | Maximum number of download tries before giving up. Minimum is `1`. |
| `backoff_millis` | Duration | `250` | Initial wait time (ms) after the first failure. |
| `backoff_multiplier` | Float | `1.5` | Factor by which the delay grows. `> 1.0` creates an exponential backoff. |
| `failover_redirect_patterns` | List | `[]` | Regex patterns to identify "Abuse" or "Blocked" redirect URLs from providers. |

### Technical Background

* **Exponential Backoff:** The wait time for each attempt is calculated as:
  $$ \text{delay} = \text{backoff\_millis} \times (\text{backoff\_multiplier}^{\text{attempt}-1}) $$
* **Failover Logic:** Providers sometimes redirect blocked requests (HTTP 302) to a "service-abuse.png" image.
  If a redirect URL matches a pattern in `failover_redirect_patterns`, Tuliprox treats it as a hard failure
  and triggers a retry instead of serving the abuse image.
* **Smart Handling:** If an upstream server sends a `Retry-After` header, Tuliprox prioritizes that value
  over the local backoff calculation.

---

## 6. GeoIP Resolution (`geoip`)

This block enables local IP-to-Country mapping.
It allows the Tuliprox Web UI to display country flags in the **"Active Streams"** tab,
providing immediate visual feedback on client locations.

```yaml
reverse_proxy:
  geoip:
    enabled: true
    url: "https://raw.githubusercontent.com/sapics/ip-location-db/refs/heads/main/asn-country/asn-country-ipv4.csv"
```

### GeoIP Parameter Details

| Parameter | Type | Default | Technical Impact |
| :--- | :--- | :--- | :--- |
| `enabled` | Bool | `false` | Global switch for GeoIP resolution. |
| `url` | String | *(Optional)* | Source URL for the GeoIP CSV database. |

### Technical Background

* **Data Format:** Tuliprox requires a CSV format with exactly three columns:
  `range_start, range_end, country_code`
  *Example:* `1.0.0.0, 1.0.0.255, AU`
* **Performance:** The database is loaded into a high-speed memory-mapped structure to ensure that resolving client locations
  adds zero latency to stream processing.
* **Automation:** To keep the data accurate, use the `GeoIpUpdate` task type within the `schedules` block.
  This periodically downloads and rebuilds the local binary lookup file.
* **Privacy:** All resolution happens locally on your server; no client IPs are ever sent to external third-party APIs for location lookups.

The CSV file must have exactly 3 columns: `range_start,range_end,country_code`.
(The DB is periodically updated via the `schedules` block using the `GeoIpUpdate` task type).

---

## 7. Stream History (`stream_history`)

This block enables persistent stream lifecycle telemetry. Tuliprox writes daily binary history files containing
successful connects, startup failures, disconnect reasons, provider-open failures, reconnect counts, latency
signals, and stable stream identity fields.

When the same channel exists multiple times across different providers, stream history gives Tuliprox the raw
event-level view for each variant. It records which variant failed, how it failed, how often it reconnects, and
whether the problem happened during startup or while streaming.

**User impact:**

* Gives you a reliable answer to questions like "Which stream failed?", "Was this a provider abort or a capacity problem?",  
  and "How often does this stream reconnect?"
* Builds the raw data foundation for later QoS analysis and failover optimization.
* Adds asynchronous background disk writes, but does not put synchronous work into the live streaming hotpath.

```yaml
reverse_proxy:
  stream_history:
    stream_history_enabled: true
    stream_history_batch_size: 128
    stream_history_retention_days: 30
    stream_history_directory: ./stream_history
    filter: Group = "News"
```

### Stream History Parameters

| Parameter | Type | Default | Technical Impact |
| :--- | :--- | :--- | :--- |
| `stream_history_enabled` | Bool | `false` | Master switch for stream telemetry. If disabled, no stream history files are written. |
| `stream_history_batch_size` | Int | `128` | Number of records buffered before the writer flushes a block to disk. Higher values reduce write frequency; lower values make new records visible sooner. |
| `stream_history_retention_days` | Int | `14` | Number of UTC day partitions retained before old history files are deleted. |
| `stream_history_directory` | String | `stream_history` under `storage_dir` | Directory for daily stream history files. Relative paths are resolved against `storage_dir`. |
| `filter` | String | empty | Only matching streams are written to the stream history. Empty records every stream. |

The `filter` uses the usual filter syntax, templates included, and is compiled once per config load; a broken
filter refuses the config. Plugin calls are not allowed in it, so nothing can block while a stream starts. The
filter reads the running stream's group, title and name, input, type, EPG id and URL; fields a running stream
does not have (year, rating, votes, genre) read as absent. A stream keeps the answer from its connect: its
disconnect is written exactly when its connect was, also across a config reload. A failed connect is judged by
the filter in force at the attempt. Streams left out appear in neither the history files nor the history view or
QoS numbers; playback, limits and notifications are unchanged.

### Technical Background

* Stream history records are written asynchronously in append-friendly daily files.
* Recorded event types include:
  * successful connect
  * startup failure (`connect_failed`)
  * disconnect
  * maintenance refusal (`maintenance_rejected`): a request answered with the maintenance stream because the
    input is in maintenance mode. These records carry the `maintenance` startup failure reason, are shown as
    "Maintenance mode" in the stream history view, and do not count as provider failures in QoS aggregation
    or provider statistics.
* Recorded QoS metadata includes:
  * disconnect reason
  * startup failure reason
  * failure stage
  * provider error class / HTTP status
  * reconnect counts
  * first-byte latency
  * stream identity fields for later aggregation

---

## 8. QoS Aggregation (`qos_aggregation`)

This block enables the periodic QoS aggregation worker. It reads stream history in the background and builds
compact per-stream QoS snapshots that summarize recent reliability.

In practice, QoS turns raw stream history into a compact health view for each channel variant. This makes it
possible to compare equivalent variants of the same channel across providers, rank them by reliability, and use
that information for channel selection and failover decisions.

**User impact:**

* Lets you see a condensed reliability view without manually scanning raw history files.
* Prepares the data that the later failover feature can use to prioritize the most reliable stream/provider candidates.
* Keeps heavy analysis work out of request handling and out of the streaming hotpath.

```yaml
reverse_proxy:
  stream_history:
    stream_history_enabled: true
  qos_aggregation:
    enabled: true
    interval_secs: 300
    compaction_interval_secs: 86400
```

### QoS Aggregation Parameters

| Parameter | Type | Default | Technical Impact |
| :--- | :--- | :--- | :--- |
| `enabled` | Bool | `false` | Enables the background QoS worker. Only effective if `stream_history.stream_history_enabled` is also `true`. |
| `interval_secs` | Int | `300` | Polling interval for the aggregation loop. Lower values update snapshots faster but increase background disk and CPU work. |
| `compaction_interval_secs` | Int | `86400` | Rebuilds `qos_snapshot.db` at this interval to reclaim B+Tree storage from expired snapshots. Set to `0` to disable automatic compaction; this does not change the rolling 30-day QoS summaries. |

### Technical Background

* The worker reads raw stream history by UTC day and stores snapshots in dedicated B+Tree databases.
* Snapshots are keyed by stable stream identity and contain rolling `24h`, `7d`, and `30d` windows.
* QoS data is persisted locally, so it survives restarts and can later be consumed by the failover feature without rescanning all history every time.
* If stream history is disabled, QoS aggregation is automatically disabled during config preparation.

---

&nbsp;

## Additional Information

### Shared HLS account replacement

A shared HLS session checks its bound account when it needs origin work. Removed, expired, disabled and runtime-blocked
accounts are replaced using available accounts from the same input pool. Manifest refreshes, segment and MAP cache misses,
key/transient fetches and existing background workers use the same preparation path. Cached media needs no new allocation.
There is no additional monitoring service or configuration setting.

Replacement retains the shared session identity, valid access leases, published timeline and cached media. Tuliprox drops
old provider cookies and recovery targets, resolves the entry URL with the replacement account, and qualifies its manifest
against the existing timeline and content/host checks before scheduling new media. Catchup retains its archive identity.
Account replacement assigns new resource IDs even when the concrete key URI is unchanged. Cached AES keys for previously
published media retain their old IDs, so the replacement manifest cannot reuse a key cached for the previous account.

If no suitable account is available, requests receive the existing temporary response with `Retry-After`; background work
uses its existing retry budgets. Failed replacement attempts are separated by at least two seconds. Full capacity, foreign
reservations, timeouts and isolated HTTP errors do not invalidate an otherwise healthy account. Replacement never borrows
an account from another source or guarantees uninterrupted playback.

### Signed redirects

A redirect-mode viewer normally leaves Tuliprox with a `302` to the provider URL. An input can
opt in to signing those answers with `options.redirect_signing` in `source.yml`: Tuliprox signs
the final URL, after failover selection and extension replacement, with HS256 JWT (`jwt`), the
nginx `secure_link` MD5 scheme (`secure_link`) or HMAC-SHA256 over path and expiry
(`hmac_sha256`), and fails closed with `503` on any signing error. Reverse playback is unchanged.
Lists of a signed input never publish the raw provider URL, whatever `mask_redirect_url` says,
and turning signing on changes the delivered lists. The signing secret comes from an
`${env:VAR}` reference or a file path and is masked in the API like the other secrets. See
[Signed redirects](source.md#signed-redirects-redirect_signing) and the recipe in the examples
chapter.

### Session TTLs for HLS (`.m3u8`) & Catchup

HLS streams do not consist of an endless TCP pipe. Instead, the player downloads small `.ts` segments every few seconds (e.g., `seg1.ts`, `seg2.ts`).

If Tuliprox selected a different provider account for every segment, providers could treat the traffic as account
hopping. Tuliprox therefore keeps a logical, confirmed slot lease for the playback:

* `hls_session_ttl_secs: 15`: After Tuliprox has forwarded actual media bytes, a cleanly finished HLS request may keep
  its provider account reserved for this playback for up to 15 seconds. Ordinary manifest-only or abandoned starts do
  not create a capacity reservation.
* Shared live HLS additionally reserves its existing slot at the first accepted origin media manifest, before releasing
  the manifest allocation. Its fixed start protection is hard-active for `1T`, soft-active through `3T`, and reserves
  provider capacity through `3T + 1s`, using that manifest's target duration `T`. Polling, retries, duration changes and
  additional access leases do not extend this window. Normal authorized media activity renews protection. The local
  entry master keeps the existing access-lease timeout and acquires no provider slot. A timely session request receives
  the configured processing budget without inheriting the original entry deadline.
* A definitive shared-start capacity failure wakes waiters and releases the matching binding immediately. It returns
  the provider-exhausted custom video, the configured disabled-video status (default `502`), or `503` when an enabled
  provider-exhausted asset is missing. The failed access lease retains that outcome; a new master may retry admission.
* A shared live-HLS resource retry keeps its already admitted slot through preparation, transfers, backoff and required
  processing using one fixed resource budget. This is a work right on the existing provider lease; it does not confirm
  media or renew normal protection. Active I/O and any work rights still count one logical slot. EOF, terminal failure,
  deadline and cancellation release only that operation's right, including direct transient response bodies. Polling and
  configuration changes cannot renew an operation's deadline. New work after normal expiry requires fresh admission.
* Archive/Catchup playback uses the same confirmed-lease principle with `catchup_session_ttl_secs: 45`.
* A closed catch-up stream that was delivered as one body (for example `.ts`) does not wait for the end of this time when
  the same player starts another playback, such as a live channel or another position. Its user connection and its
  provider slot are free at once. Other players still have to wait. HLS archives keep their reservation, because
  between two segments a closed player looks the same as a playing one.
* Provider errors, preemption, kicks and timeouts release the lease immediately rather than keeping the reconnect window.
* `provider_affinity_ttl_secs: 120`: When a player pauses its requests longer than the reconnect window (for example
  while buffering), the lease expires but the playback still prefers the provider account that last delivered its
  media for another 120 seconds. This preference holds no slot: other playbacks can still use that account, and if it
  is full, the playback falls back to the normal provider order. A full preferred account never receives a grace
  over-allocation while another account has a free slot. Provider errors on the preferred account, preemption, kicks
  and timeouts end the preference immediately; a failure on a fallback account keeps it. The preference applies to
  reconnect-capable playback (HLS, DASH, Catchup, VOD), not to one-shot live MPEG-TS responses. `0` ends it together
  with the reconnect window; values above `86400` are rejected.

#### Playlist refreshes and client IP changes

The playback owner of proxied live HLS contains the client IP, so that several devices of one user with the same app
stay separate playbacks. A player that refreshes its playlist from alternating client IPs (dual-stack IPv4/IPv6,
WLAN/mobile switching behind a reverse proxy) would therefore create a new owner on every IP change, and that owner
could be placed on another provider account.

With `hls_wrap_media_playlist: true` (default) and the shared HLS cache off, Tuliprox answers an entry request whose
provider returns a media playlist with a single-variant master playlist. Its only URI is a sealed `/hls/...` token
URL that carries the session token. The player refreshes that URL, so every refresh keeps the original owner, lease
and provider account regardless of the client IP:

* The playlist downloaded on the entry request is handed to the immediate variant request (once, for at most one
  target duration), so channel start does not fetch the same playlist twice.
* A refresh after the session has expired recreates the session from the token. It runs the same content access
  checks and admission as the entry route; a sealed token of another user, channel or user agent is rejected, and a
  session that was evicted, kicked or terminated is not recreated.
* Child playlists of an upstream master are only fetched from the provider account that resolved them.

With the shared HLS cache on, the playback owner does not contain the client IP, and this setting has no effect.

#### Low-Latency HLS

Tuliprox serves proxied live HLS as regular HLS. It does not forward the blocking playlist reload directives
(`_HLS_msn`, `_HLS_part`, `_HLS_skip`) to the provider, so it removes the Low-Latency HLS signalling from every
proxied playlist: `#EXT-X-PART`, `#EXT-X-PART-INF`, `#EXT-X-PRELOAD-HINT` and `#EXT-X-RENDITION-REPORT` are
dropped, and `#EXT-X-SERVER-CONTROL` keeps only `HOLD-BACK`. Players then poll the playlist and load full segments,
with the latency of regular HLS. An `#EXT-X-SKIP` tag of a delta playlist is kept, so the sequence numbers of the
listed segments stay correct.

---

### Archive Proxy Behavior & Live Playback Invariant

When Tuliprox operates as a reverse proxy, it can securely proxy upstream archive/catchup requests.

* **Live Playback Invariant:** A standard live stream request (e.g., `/m3u-stream/live/user/password/1234.m3u8`) **always** starts  
  current live playback. Normal live requests never activate archive mode, even if arbitrary query parameters are added by the player.
* Archive mode is only activated through a dedicated catchup endpoint (such as the generated Tuliprox catchup URLs) or a signed marker  
  generated by Tuliprox itself.
* Live and archive requests are completely isolated and never share the same session key.
* Catch-up links are bound to the credentials of the user they were issued to. They stop working after a password
  change or a user rename. Links issued by a version without this binding no longer work: reload the M3U playlist.

---

### Shared Live Streams

Tuliprox can share a live stream (`share_live_streams.mpeg_ts: true` in the target options of `source.yml`).
If 5 users watch the same Live-TV channel, Tuliprox pulls the stream only 1x from the provider and multicasts the bytes locally to 5 clients.

Tuliprox keeps an in-memory ring buffer of the recent stream (`shared_burst_buffer_mb`, default `12`).
This ring buffer is the lag reserve for slow subscribers. The value is a minimum: a larger channel buffer raises the
ring size (12 KiB per channel buffer slot), and a single chunk larger than the ring is kept whole.

When a new viewer connects, Tuliprox determines the start point using `shared_burst_secs` (default `10`).
The viewer starts at the newest keyframe (PAT/PMT followed by a video keyframe) that arrived at least this many seconds ago.
The decoder can synchronize immediately while retaining a small prebuffer.
Typical join delay is about 10-12 seconds behind live instead of buffer size divided by bitrate (for example, 21 seconds at 12 MB HD).

If no keyframe is that old, Tuliprox starts at the oldest buffered keyframe, so the viewer can start less than
`shared_burst_secs` behind live.
If no keyframes are detected (such as non-TS or scrambled streams), the start point falls back to arrival time alone.
The same fallback applies when the newest suitable keyframe is more than 10 seconds older than the requested start,
so a stream whose keyframes stop being detected does not fall back to a long delay.
Setting `shared_burst_secs: 0` sends the whole burst buffer from its oldest byte.

Raise `shared_burst_secs` when the stream keeps buffering (bursty delivery, VPN); lower it for a shorter delay on a
steady connection. At high bitrates the 12 MB ring may hold less than 10 s, then the viewer starts at the oldest
buffered keyframe (raise `shared_burst_buffer_mb` if needed).

The value can be overridden where only some providers need it. The first one that is set applies:

1. `shared_burst_secs` of the [failover group settings](failover-groups-settings.md#shared_burst_secs), the target
   override before `config.yml` (streams of failover groups only)
2. `options.shared_burst_secs` of the [input](source.md) that delivers the stream; for a group this is the input of the
   member the stream starts with
3. `reverse_proxy.stream.shared_burst_secs`

A running stream keeps the value it started with, also after a member switch.

#### Start-up burst of the provider

Many providers send 15-25 seconds of media within the first one or two seconds of a new connection and then continue
in real time. A fresh start of a shared live MPEG-TS stream (`Live` channels only) and the first member of a failover
group stream with runtime failover (`playback.failover.enabled: true`, item type `Live`, MPEG-TS payload) begin at
the first keyframe at once and pass the whole provider burst to the player, which buffers it; the viewer then stays
as far behind live as the burst was long. A member switch inside a running group stream is different: the player is
already playing, so Tuliprox holds the new member until its burst is over and splices it in at the newest keyframe
that is at least `shared_burst_secs` of media behind the newest data, counting the media the player still has
buffered (see [Failover while watching](failover-groups-settings.md#failover-while-watching)). A direct live stream
(not shared, and not a group stream with runtime failover) also starts at once and keeps the provider burst; this
includes a group member that is opened without runtime failover. The media time comes from the stream's PCR clock,
so the arrival time of the burst does not matter.

* A fresh start waits only until the first PAT/PMT and video keyframe are complete, at most 5 seconds and 32 MB
  for a shared stream; then it starts at the first PAT. Streams that are not MPEG-TS pass through after the sync
  probe.
* The switch hold lasts at most 4 seconds, or half of `no_data_timeout_secs` when that is shorter. No data reaches
  the viewer during the hold, so keep `shared_subscriber_idle_timeout_secs` above the hold.
* With `shared_burst_secs: 0` a switch starts at its first keyframe and passes its whole start-up burst on; a new
  subscriber of a running shared stream receives the whole burst buffer.

Each viewer has a distinct subscriber identity even when several viewers arrive through the same reverse-proxy socket.
The per-subscriber delivery queue is bounded by both chunk count and retained bytes. A client that stops making progress
is disconnected after `shared_subscriber_idle_timeout_secs`; it cannot indefinitely retain the burst buffer or stall
other viewers. If initial burst replay cannot complete, that subscriber ends instead of silently skipping missing data
and continuing with the live tail.

---

### The "VLC Seek Problem" & Grace Periods

When a user fast-forwards or rewinds a VOD, the player calculates the new byte offset, drops the old TCP connection,
and immediately fires a new HTTP GET request (with a `Range` header) to Tuliprox.

**The Problem:** It takes milliseconds to seconds for the upstream provider to realize the old connection is dead.
If you have a `max_connections: 1` limit at the provider, they will view this new seek-request as a *second concurrent stream*
and reject it with an HTTP 509 (Bandwidth Exceeded) or HTTP 401 error.

**The Tuliprox Solution:**

* `grace_period_millis: 2000`: Tuliprox grants the user a temporary over-allocation (Grace) for exactly this duration.
* `grace_period_hold_stream: true`: Tuliprox artificially holds back the video data to the client,
  waiting for the grace check to finish, so it doesn't trigger the provider prematurely.
* After the milliseconds expire, Tuliprox checks internally: Is the old connection truly gone now? <br>
  If Yes ➔ Data flows.<br>
  If No ➔ The new connection is hard-killed (serving the `user_connections_exhausted.ts` video)
  because the user is actually illegally watching twice.
* `grace_period_timeout_secs: 4`: A hard timeout limit for overlapping "ghost sessions" to expire.
