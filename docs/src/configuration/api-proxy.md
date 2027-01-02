# 🛡️ Pillar 3: `api-proxy.yml` (Server, Users & RBAC)

The `api-proxy.yml` file acts as your Edge Gateway. It defines the public-facing URLs (virtual servers) that Tuliprox
advertises
in its playlists, manages your end-users, and dictates which playlists (`targets`) those users can access, along with
their
specific permissions, proxy modes, and priorities.

## Top-level entries

```yaml
auth_error_status: 403
use_user_db: false
credential_generation:
server:
plans:
user:
```

### Global Parameters

| Parameter               | Type   | Required | Default   | Technical Impact & Background                                                                                                                                                                                                                                                                                                                                                                                                   |
| :---------------------- | :----- | :------: | :-------- | :------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------ |
| `auth_error_status`     | Int    | No       | `403`     | The HTTP status code Tuliprox returns when a player sends invalid credentials or tokens. (Only applies to [Xtream/M3U API Endpoints](#api-endpoints-for-clients-players), stream paths, and resource paths, NOT the Web UI / REST API).                                                                                                                                                                                         |
| `use_user_db`           | Bool   | No       | `false`   | If set to `true`, Tuliprox migrates all users from this YAML file into a highly performant SQLite database (`api_user.db`). **From then on, Tuliprox ignores the users in the YAML file!** You **must** subsequently manage users entirely via the Web UI Dashboard. Switching the option to `false` or `true` automatically migrates users back to the corresponding file (`false` → `api-proxy.yml`, `true` → `api_user.db`). |
| `credential_generation` | Object | No       | see below | Rules for the username, password and token pre-filled when creating a user in the Web UI. See [Credential Generation](#credential-generation).                                                                                                                                                                                                                                                                                  |
| `server`                | List   | Yes      | `[]`      | See [Server Definitions](#1-server-definitions-server) for how to define servers.                                                                                                                                                                                                                                                                                                                                               |
| `plans`                 | List   | No       | `[]`      | Reusable user capability tiers. See [User Plans](#3-user-plans-plans).                                                                                                                                                                                                                                                                                                                                                          |
| `user`                  | List   | No       | `[]`      | See [User Definitions](#2-user-definitions-user) for how to define users & permissions.                                                                                                                                                                                                                                                                                                                                         |

### Subsections (Object Keys)

| Block    | Description                                           | Link                                        |
|:---------|:------------------------------------------------------|:--------------------------------------------|
| `server` | Virtual server endpoints exposed to clients.          | [See section](#1-server-definitions-server) |
| `user`   | User credentials, proxy modes, and access management. | [See section](#2-user-definitions-user)     |
| `plans`  | Reusable capability tiers referenced by users.        | [See section](#3-user-plans-plans)          |

### Credential Generation

When you create a new user in the Web UI, Tuliprox pre-fills `username`, `password` and `token` with random values.
`credential_generation` controls how these values look. Every part is optional; the defaults match the built-in
behavior.

```yaml
credential_generation:
  username:
    segments:                       # ordered parts, e.g. CTR287
      - { length: 3, chars: "A-Z" }
      - { length: 3, chars: "0-9" }
  password: { length: 8, exclude: "O0" }
  token:    { length: 12, chars: "A-Za-z0-9", exclude: "1lI0O" }
```

Each of `username`, `password` and `token` uses **either** the flat form (`length`, `chars`, `exclude`) **or** a
`segments` list of objects with the same keys. The generated value is the concatenation of all segments in order.
Giving both forms for one credential is an error.

| Key        | Type   | Default                                                  | Description                                                                                                                 |
| :--------- | :----- | :------------------------------------------------------- | :-------------------------------------------------------------------------------------------------------------------------- |
| `length`   | Int    | `6`                                                      | Number of generated characters (1-64). The total over all segments must not exceed 64.                                      |
| `chars`    | String | `A-Z0-9` (`username`, `password`), `A-Za-z0-9` (`token`) | Allowed characters: literals and ranges such as `a-f`. Escape a literal dash as `\-`. Missing or empty uses the default.    |
| `exclude`  | String | empty                                                    | Literal characters removed from `chars`, for example `1lI0O` to avoid look-alikes.                                          |
| `segments` | List   | empty                                                    | Ordered list of `{length, chars, exclude}` objects. Mutually exclusive with the flat keys; at least one entry when present. |

Only ASCII letters, digits and `! . _ ~ -` are accepted in `chars`. Whitespace, URL-reserved characters
(such as `? / # % & : @ + =`) and non-ASCII characters are rejected with an error naming the character, because
credentials are embedded in stream URLs. The effective charset of every segment (`chars` minus `exclude`) must not be
empty.

---

## 1. Server Definitions (`server`)

Here you define multiple named "virtual servers". A server object describes the host structure that Tuliprox injects
into the
stream URLs when generating M3U or Xtream playlists.

Typically, you define at least two: one for internal LAN access and one for external access via a reverse proxy (like
Traefik or Nginx).
One server **must** strictly be named `default`.

This example matches a setup with an internal default server and an external server using the path `/tuliprox`.

```yaml
server:
  - name: default
    protocol: http
    host: 192.168.0.3
    port: 80
    timezone: Europe/Paris
    message: Welcome to tuliprox
  - name: external
    protocol: https
    host: my-external-domain.com
    port: 443
    timezone: Europe/Paris
    message: Welcome to tuliprox
    path: tuliprox
```

### Server Parameters

| Parameter  | Type   | Required | Default               | Technical Impact & Background                                                                                                                                                                             |
|:-----------|:-------|:--------:|:----------------------|:----------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------|
| `name`     | String |   Yes    |                       | Internal reference ID (e.g., `external`).                                                                                                                                                                 |
| `protocol` | String |   Yes    |                       | `http` or `https`. **Note:** Tuliprox does not perform TLS termination itself; it does not support native HTTPS traffic. You need an SSL terminator/proxy like Traefik or Nginx in front of it for HTTPS. |
| `host`     | String |   Yes    |                       | The domain or IP address transmitted to the client.                                                                                                                                                       |
| `port`     | String |    No    | `None`                | The port your external proxy listens on (usually `443` for HTTPS).                                                                                                                                        |
| `timezone` | String |    No    | `UTC`                 | Defines the timezone sent to the client via the Xtream API.                                                                                                                                               |
| `message`  | String |    No    | `Welcome to tuliprox` | The welcome message displayed in IPTV players supporting the Xtream API.                                                                                                                                  |
| `path`     | String |    No    | `None`                | **Background:** If you host Tuliprox not on a subdomain (`tv.dom.com`) but in a subdirectory (`dom.com/iptv`), specify `iptv` here. Tuliprox will automatically prefix all output URLs with this path.    |

---

## 2. User Definitions (`user`)

Users in Tuliprox are strictly bound to a specific `target` (defined in `source.yml`). A single target can have multiple
user
credentials attached to it.

Moving a user to another target in the Web UI or via the user API clears that user's saved favourites and target-bound
watch progress (movies and episodes), because those IDs belong to the old target. Watch positions of recordings and
non-target state (such as music state and user preferences) are kept. Other edits on the same target and failed saves
leave favourites and watch progress unchanged.

> **Important:** When you define credentials for a `target`, ensure that this target has an output format of `xtream` or
`m3u` configured in your `source.yml`.

```yaml
user:
  - target: my_livingroom_target
    credentials:
      - username: john
        password: mysecurepassword
        token: auth_token_abc
        proxy: reverse
        output_clusters: "[live, vod]"
        server: default
        max_connections: 1
        epg_timeshift: Europe/Paris
        status: Active
        ui_enabled: true
        priority: -10

      # Compact inline syntax is also supported:
      - { username: x3452, password: p, token: 4342sd, proxy: redirect, output_clusters: "[live, vod, series]", server: external, epg_timeshift: -2:30 }
```

**Crucial Concept:** By default, Tuliprox acts purely as a stream mapper. If you want Tuliprox to actively evaluate the
`status`,
enforce the `exp_date`, or kick users who breach their `max_connections`, you **must** set `user_access_control: true`
globally
in your `config.yml`. Without it, these fields are purely cosmetic!

With `user_access_control: true` the same checks also apply to the Web UI and the Player API: a user whose `status`
is not `Active` or `Trial`, or whose `exp_date` has passed, cannot sign in. After a correct password the sign-in page
shows the reason (expired, disabled, banned, not active yet). Tokens issued before the change are rejected. A user
whose `plan` cannot be resolved or whose `filter` is invalid is refused regardless of `user_access_control`.

### Credential Parameters (Deep-Dive)

| Parameter               | Type     | Required | Default    | Technical Impact & Background                                                                                                                                                                                                                                                                                                                                                                                                         |
|:------------------------|:---------|:--------:|:-----------|:--------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------|
| `username` / `password` | String   |   Yes    |            | The standard Xtream-Codes / M3U credentials used for authentication. Must be unique and must not start with `music:` (reserved prefix of the music state keys, see [Music API](<./music-api.md>)).                                                                                                                                                                                                                                    |
| `token`                 | String   |    No    | `None`     | Allows login via a URL parameter (`?token=XYZ`) instead of user/pass. Must be globally unique if set.                                                                                                                                                                                                                                                                                                                                 |
| `proxy`                 | Enum     |    No    | `redirect` | Defines the proxy mode for this user (see [proxy modes](#proxy-modes-proxy) below).                                                                                                                                                                                                                                                                                                                                                   |
| `proxy_by_network`      | List     |    No    | `None`     | Proxy mode by client network: the first rule whose `networks` contain the client address wins, otherwise `proxy` counts. See [Proxy Mode by Network](#proxy-mode-by-network) below.                                                                                                                                                                                                                                                   |
| `output_clusters`       | List     |    No    | `all`      | Optional per-user cluster filter for the assigned target. Supported values are `live`, `vod`, and `series`. This controls which clusters are exposed to the user in generated playlists and stream/API responses. At least one cluster should be selected for the filter to be meaningful. If the field is omitted, or resolves to no active cluster selection, the filter is treated as inactive and **all clusters are delivered**. |
| `server`                | String   |    No    | `default`  | Which server block (host/port) is rendered into the playlist for this user.                                                                                                                                                                                                                                                                                                                                                           |
| `epg_timeshift`         | String   |    No    | `None`     | Shifts EPG times for users in different time zones. Formats supported: `[-+]hh:mm` or `TimeZone`. Examples: `-2:30` (minus 2h30m), `1:45` (1h45m), `+0:15` (15m), `2` (2h), `:30` (30m), `:3` (3m), `Europe/Paris`, `America/New_York`. Only applies when `epg_url` is configured.                                                                                                                                                    |
| `epg_request_timeshift` | String   |    No    | `None`     | Shifts EPG times for users in different time zones specifically to adjust catchup requests                                                                                                                                                                                                                                                                                                                                            |
| `max_connections`       | Int      |    No    | `0`        | Hard limit of concurrent streams for *this* user. `0` = Unlimited. **Requires** `user_access_control: true` in `config.yml` to be enforced.                                                                                                                                                                                                                                                                                           |
| `soft_connections`      | Int      |    No    | `0`        | Additional streams allowed *above* `max_connections`. The total concurrent allowance is `max_connections + soft_connections`, so `max_connections: 1` with `soft_connections: 1` permits two concurrent streams. Soft streams are preempted before normal ones. `0` = no extra allowance. **Requires** `user_access_control: true` in `config.yml` to be enforced.                                                                    |
| `status`                | Enum     |    No    | `Active`   | Possible values: `Active`, `Trial`, `Expired`, `Banned`, `Disabled`, `Pending`. **Requires** `user_access_control: true` in `config.yml` to block non-active streaming.                                                                                                                                                                                                                                                               |
| `exp_date`              | UnixTs   |    No    | `None`     | Locks the user out after this Unix timestamp. **Requires** `user_access_control: true` in `config.yml` to be enforced.                                                                                                                                                                                                                                                                                                                |
| `exp_date_from_inputs`  | Bool     |    No    | `false`    | Shows the expiry of the provider accounts in the player's account info (see [Expiry from inputs](#expiry-from-inputs-exp_date_from_inputs) below).                                                                                                                                                                                                                                                                                    |
| `ui_enabled`            | Bool     |    No    | `true`     | Allows this specific user to log into the Web UI to manage their own favorites/bouquets.                                                                                                                                                                                                                                                                                                                                              |
| `priority`              | Int (i8) |    No    | `0`        | Stream preemption priority. Priority range: `-128` to `127`, where `-128` has the highest priority. Negative numbers are explicitly allowed for top-tier access. (see [user priority](#user-priorities-priority) below)                                                                                                                                                                                                               |
| `network_access`        | Block    |    No    | `None`     | Per-user network/country access restrictions. Uses OR logic — matching ANY `allowed_networks` (CIDR) OR ANY `allowed_countries` grants access. Requires GeoIP for country checks. The trusted client address counts: the connection address or a trusted proxy's address. See [Network Access Restrictions](#network-access-restrictions) and [Trusted Proxies](./reverse-proxy.md#trusted-proxies-trusted_proxies) below.            |
| `plan`                  | String   |    No    | `None`     | Name of a [user plan](#3-user-plans-plans). Unset user values (`output_clusters`, `max_connections`, `soft_connections`) inherit from the plan; explicit user values always win. The plan's content `filter` is always applied.                                                                                                                                                                                                       |
| `filter`                | String   |    No    | `None`     | Filter DSL expression restricting which content this user sees. AND-combined with the plan filter when both are set, so a user filter can only narrow a plan, never widen it.                                                                                                                                                                                                                                                         |
| `player_features`       | Block    | No       | `None`     | Player API features and DVR permissions for this user (see [Player Features](#player-features-player_features)). Overrides plan settings field-by-field.                                                                                                                                                                                                                                                                              |
| `subsonic_password`     | String   | No       | `None`     | Optional separate password for the music API only (see [Music API](./music-api.md)). When set, `/rest` accepts only this password for the user (by token, by `apiKey`, or by legacy `p=` when enabled) and the normal password fails there. It never grants IPTV access. When unset, the normal password works for music. A blank value counts as unset.                                                                              |
| `music_id`              | String   | No       | `None`     | Stable per-account id that keys the account music state (see [Music API](<./music-api.md>)). Accounts created through the API or the Web UI get a generated one and keep it across updates and renames; delete plus recreate with the same username starts with empty music state. Two accounts must not share one explicit value. Without one, the state keeps the legacy username-derived file. A blank value counts as unset.      |

---

### Expiry from Inputs (`exp_date_from_inputs`)

With `exp_date_from_inputs: true`, the Xtream account info of the user (`user_info.exp_date`) shows when the provider
accounts behind the user's target expire. Tuliprox reads the known dates only and sends no provider request.

- Every enabled input of the target counts with its account (or alias) that stays valid longest.
- The earliest of these dates is shown.
- Disabled inputs and accounts, expired accounts, and accounts without an `exp_date` do not count. Without any date the
  answer is the same as without the option.
- With `user_access_control: true`, an earlier `exp_date` of the user wins and stays enforced. The provider date is
  only shown, it never locks the user out.
- With `user_access_control: false`, the user's own `exp_date` is not shown, as before.

---

### Network Access Restrictions

Tuliprox supports per-user network access restrictions to limit streaming based on the client's IP address or geographic location.

The rules also apply to the Player API: token sign-in and refresh (`POST /auth/token`, `/auth/refresh`) and every
request with the user's token (`/api/v1/me/*`, the event WebSocket, recordings, user settings, MCP) answer `403` from a
network the rules do not allow.

**How it works:**

- Uses OR logic — matching ANY `allowed_networks` (CIDR range) OR ANY `allowed_countries` grants access
- `allowed_networks`: CIDR notation for IPv4 and IPv6
  (e.g., `192.168.0.0/16`, `10.0.0.0/8`, `192.168.1.1/32` for a single IPv4,
  `2001:db8::/32` or `2001:db8::1/128` for IPv6)
- `allowed_countries`: ISO 3166-1 alpha-2 country codes (e.g., `DE`, `US`). Requires GeoIP database
- If no restrictions are configured, all IPs are allowed
- If GeoIP is unavailable and country restrictions exist, access is denied by default
- The global `reverse_proxy.geoip.unavailable_policy` setting can explicitly change only the GeoIP-unavailable case:
  - `deny` (default): country-based restrictions deny when GeoIP is disabled, missing, or not loaded
  - `allow`: explicit risk acceptance; country-based restrictions allow when GeoIP is unavailable
- CIDR-only misses, unknown countries, and country mismatches still deny

**Reverse proxy dependency:** The trusted client address counts (see [Trusted Proxies](./reverse-proxy.md#trusted-proxies-trusted_proxies)).
Forwarding headers only count from a trusted proxy. Without a trusted proxy in front, the connection
address counts and the rules see the real peer. If your reverse proxy doesn't set these headers, or is not
listed in `reverse_proxy.trusted_proxies`, network restrictions will not see the client behind it.

**Example:**

```yaml
network_access:
  allowed_networks:
    - "10.200.0.0/16"    # VPN range
    - "192.168.1.1/32"   # Single IP
    - "2001:db8::/32"    # IPv6 range
  allowed_countries:
    - DE                 # Germany
    - AT                 # Austria
```

Global GeoIP-unavailable policy example:

```yaml
reverse_proxy:
  geoip:
    enabled: true
    unavailable_policy: deny # default; use allow only as explicit risk acceptance
```

**Operator logging:** Denied requests emit structured logs:
`Network access denied: user="john" client_ip="203.0.113.5" reason=no_country_match`. Possible reasons:
`no_cidr_match`, `no_country_match`, `geoip_unavailable`, `country_unknown`, `malformed_client_ip`.

---

### Failed Sign-ins

Repeated failed sign-ins are held back. This covers the Web UI sign-in and every request that carries a player password
or token: `player_api.php`, `get.php`, `xmltv.php`, the stream and resource URLs, the Stremio addon and HDHomeRun basic
auth. A held back request gets `429 Too Many Requests` with a `Retry-After` header. Subsonic `/rest` keeps its own
throttle and answers with Subsonic errors, not with `429`.

- Three failures are free. The fourth blocks for two seconds, and every further failure doubles the block up to 15
  minutes. A record that is idle for one hour starts over. While blocked, non-proven requests are answered with `429`
  without checking credentials, and refusals do not extend an active block unless the 50-secret cap is crossed;
  credential lookups resume once the block expires.
- For player requests only distinct secrets count, and each record keeps a ring of the last 16 wrong or refused
  secrets. A device that retries one of those 16 wrong passwords counts once; once 16 newer distinct secrets push it out
  of the ring, repeating it counts again. A secret that was only refused while blocked counts once toward the
  50-secret cap and arms the block on its first real failed lookup after the block expires. The Web UI sign-in and
  Subsonic count every attempt.
- Failures count per client address, and per username from that address (token-only requests without a username count
  per client address). Another address is never blocked, so nobody can lock you out by guessing your username. For IPv6
  the whole `/64` prefix is one address. The client address is the one described in
  [Trusted Proxies](./reverse-proxy.md#trusted-proxies-trusted_proxies).
- Player requests, the Web UI sign-in and Subsonic are counted apart.
- For player requests, a password or token that worked from an address in the last 24 hours (a proven credential)
  bypasses active blocks for that address, so a working player is not held back by another device behind the same
  address.
- After more than 50 distinct secrets (including distinct secrets refused with `429` while blocked) for one username at
  an address, the proven-credential bypass ends for that username at that address and a 15-minute block starts until the
  record has been idle for one hour. Other usernames at the same address keep their proven bypass, and new devices for
  other usernames can sign in again once the address block expires. Token-only requests (without a username) do not
  count `429` refusals and have no 50-secret cap, so proven tokens always keep bypassing blocks. Blocks still last at
  most 15 minutes.
- The records live in memory, are bounded, and are lost on restart.

Behind a reverse proxy that is not a trusted proxy, all clients share the address of the proxy and therefore also the
block for new sign-ins.

### Proxy Mode by Network

`proxy_by_network` picks the proxy mode of a user by the network of the client. The rules are checked in order; the
first rule with a network that contains the client address wins. Without a match, or without a readable client
address, the configured `proxy` counts. An IPv4-mapped IPv6 address counts as its IPv4 address. Every entry of
`networks` needs CIDR notation (a plain address without a prefix length is not accepted, like in
`network_access.networks`), and a rule without networks is a configuration error.

```yaml
proxy: reverse
proxy_by_network:
  - networks: ["192.168.0.0/16", "fd00::/8"]
    proxy: redirect
```

With this setting, players at home get redirect URLs while players outside the home network get streams through the
server. A playlist that was loaded at home keeps its redirect URLs until the player loads it again.

**Which client address counts.** A player must not be able to claim an address at home:

- The connection address counts unless the peer is a trusted proxy, see
  [Trusted Proxies](./reverse-proxy.md#trusted-proxies-trusted_proxies). `X-Forwarded-For` and `X-Real-IP` from any
  other peer are ignored.
- Without a `reverse_proxy.trusted_proxies` list every local peer is a trusted proxy. The last entry of
  `X-Forwarded-For` is the client, because the proxy appended it. If that entry is local and others stand before it,
  the client is unknown and no rule matches.
- With a list only the listed peers are trusted proxies. Their entries in `X-Forwarded-For` are skipped from the end,
  and the first other address is the client.
- If `X-Real-IP` and `X-Forwarded-For` name different clients, the client is unknown and no rule matches.
- Two reverse proxies in a row (for example a Cloudflare tunnel and nginx) both belong on the list. Both must send the
  headers: a proxy that sends none is seen as the client, and its own address can match a rule.
- The reverse proxy must set `X-Real-IP` itself or append the address to `X-Forwarded-For`. A proxy that passes the
  headers of the player on unchanged lets the player choose its address.
- Some container setups (for example Docker Desktop or rootless containers) hide the address of the player behind a
  local one. Use no network rules there unless a reverse proxy in front sets the headers.

**Going back to an older version.** With `use_user_db: true` the user database gets this field with the next save, also
for users without rules. A version without `proxy_by_network` cannot read such a database, and it refuses an
`api-proxy.yml` with `proxy_by_network` rules. If you may want to go back,
stop the server before the update and copy the configuration directory, which holds `api_user.db`, and the storage
directory.

---

### Per-User Cluster Selection (`output_clusters`)

`output_clusters` lets you restrict a specific user to only the clusters intended for that account on the assigned
`target`.

Supported values:

- `live`
- `vod`
- `series`

Example:

```yaml
user:
  - target: family_target
    credentials:
      - username: live_only
        password: secret
        output_clusters: "[live]"

      - username: vod_series_only
        password: secret
        output_clusters: "[vod, series]"
```

Behavior:

- The filter applies per user, not per target globally.
- It affects playlist/API visibility and stream delivery for that user.
- At least one cluster should be selected if you want an active filter.
- If no cluster is selected, the filter is considered inactive and Tuliprox falls back to delivering **all**
  clusters.

This means an empty or missing `output_clusters` value does **not** block all content. It means "use the full target
without cluster restriction".

---

### Proxy Modes (`proxy`)

This is the most crucial field governing traffic flow for the user. When to use which?

- **`redirect`** *(Default)*: Tuliprox responds to the client with an HTTP 302 Redirect,
  pointing directly to the upstream provider's URL (or rotating through DNS failover IPs).
  - *When to use:* To save massive bandwidth on your server (Tuliprox only acts as a matchmaker).
  - *Tradeoff:* **No** connection limits, buffering, bandwidth throttling, or custom fallback videos are applied!
- **`reverse`**: Tuliprox downloads the video stream from the provider onto your server and pipes it to the client.
  - *When to use:* This is required for connection limits, fallback videos, caching, bandwidth throttling, and shared
      streams to function.
- **Partial Syntax**: You can mix and match! `reverse[live]` forces Live-TV through Tuliprox
  (allowing shared streams) but redirects VODs (saving bandwidth).
  `reverse[live,vod]` routes everything except Series episodes through Tuliprox.

### User Priorities (`priority`)

**Architecture Detail:** Tuliprox utilizes a *Unix Nice-Scale* (value range `-128` to `127`). A **lower** number means a
**higher**
priority. The default is `0`.

**Practical Use Cases:**

1. **Admin Override:** Set your personal user to `-10`. Set your friends to `0`.
   If provider limits are exhausted, you will forcefully kick a friend to watch TV.
2. **Family vs Guests:** Set your TV to `0`, kids to `10`, and guests to `20`. Guests get kicked first.

**The Preemption Scenario:**
Your upstream provider allows 2 concurrent connections. User A (Priority `0`) is watching TV.
User B (Priority `0`) is watching a VOD. The provider limit is exhausted.
Now you, the Admin (User C with Priority `-10`), want to watch.

1. Because your priority is *higher* (lower number), Tuliprox scans for active connections with the *lowest* priority on
   that specific provider.
2. Since A and B are tied (both `0`), Tuliprox targets the stream that has been running the longest (tie-breaker based
   on stream age).
3. Tuliprox forcefully terminates User A's provider connection, serves User A a fallback video
   (`low_priority_preempted.ts`), and instantly claims the freed provider slot for you.

*(Note: Only connections with exactly one active listener are eligible for eviction — shared connections with multiple
listeners are not interrupted.
Internal FFprobe metadata probe tasks run by default at the absolute lowest priority (`127`) and are immediately
preempted/killed if any real user needs the slot.)*

---

### EPG Timeshift Configuration Guide

#### What is an EPG Timeshift?

**EPG (Electronic Program Guide)** timeshift allows you to adjust TV program times to match your local time zone. This
is especially useful when:

- You live in a different time zone than your IPTV provider
- You want to view programs as if they were aired at a different time
- Your EPG data is in one time zone, but you need it displayed in another

---

#### The Two EPG Timeshift Fields

When configuring users in Tuliprox, you'll find two separate fields for EPG timeshift:

| Field                   | Purpose                                                         | When to Use                                                        |
|-------------------------|-----------------------------------------------------------------|--------------------------------------------------------------------|
| `epg_timeshift`         | Shifts EPG times for **XMLTV/EPG requests** (regular EPG files) | Use when you want ALL EPG times globally shifted for this user     |
| `epg_request_timeshift` | Adjusts client-provided time ranges for **XTream Catchup API**  | Use when you need to shift catchup time requests (start/end times) |

---

#### When to Use Which Field?

##### Use `epg_timeshift` for

✅ **XMLTV EPG Requests**

- When clients request EPG via `/xmltv.php` or `/epg` endpoints
- When serving EPG files to applications
- When you want ALL program times adjusted to your time zone

**Example:** You're in Paris (UTC+2) and your provider is in UTC. All EPG times should be 2 hours earlier.

---

##### Use `epg_request_timeshift` for

✅ **XTream Catchup API**

- When clients request catchup via `/timeshift` or `/streaming/timeshift.php`
- When clients provide their own time ranges (`start`, `end`, `duration`)
- When you need to shift those client-provided times to match your needs

**Example:** A client requests catchup from 14:00-16:00. You want these times shifted to match your local time zone.

---

##### Key Difference

| Feature               | `epg_timeshift`             | `epg_request_timeshift`                     |
|-----------------------|-----------------------------|---------------------------------------------|
| Affects               | All EPG program times       | Client-provided catchup time ranges only    |
| Used in               | XMLTV/EPG endpoints         | XTream Catchup API                          |
| Global or Per-Request | Global (affects entire EPG) | Per-request (adjusts client-provided times) |

---

#### Supported Time Formats

Both fields support the same time formats:

| Format      | Example                            | Meaning                           |
|-------------|------------------------------------|-----------------------------------|
| `[-+]hh:mm` | `-2:30`, `+1:00`                   | Fixed offset in hours and minutes |
| `hh:mm`     | `2:00`, `:30`                      | Positive offset (implies +)       |
| `TimeZone`  | `Europe/Paris`, `America/New_York` | IANA timezone name                |

##### Common Examples

| Format        | Value              | Description             |
|---------------|--------------------|-------------------------|
| Fixed offset  | `-2:00`            | Minus 2 hours           |
|               | `+1:30`            | Plus 1 hour 30 minutes  |
|               | `2:00`             | Plus 2 hours (positive) |
|               | `:30`              | Plus 30 minutes         |
|               | `:3`               | Plus 3 minutes          |
| Timezone name | `Europe/Paris`     | Paris time zone         |
|               | `America/New_York` | New York time zone      |
|               | `Asia/Tokyo`       | Tokyo time zone         |

---

#### Configuration Examples

##### Example 1: User in Paris, No Additional Catchup Offset

**Scenario:** You're in Paris (UTC+2) and your IPTV provider uses UTC. You want all EPG programs shown in Paris time.
Catchup times should not be adjusted.

```yaml
# config.yml
api_proxy:
  users:
    - username: paris_user
      password: ***
      epg_timeshift: Europe/Paris          # ✅ All EPG in Paris time zone
      epg_request_timeshift: None        # ✅ No adjustment for catchup
```

---

##### Example 2: User in New York, -1h30 for Everything

**Scenario:** You're in New York (UTC-5 in winter, UTC-4 in summer). Your EPG is in UTC. You want to shift everything by
-1h30.

```yaml
# config.yml
api_proxy:
  users:
    - username: ny_user
      password: ***
      epg_timeshift: America/New_York    # ✅ EPG in New York time zone
      epg_request_timeshift: -1:30     # ✅ Catchup also shifted by -1h30
```

---

##### Example 3: User in Berlin, -2h Only for Catchup

**Scenario:** You're in Berlin (UTC+1). Your EPG is already in Berlin time zone. However, when clients request catchup,
you want to adjust their times by -2 hours.

```yaml
# config.yml
api_proxy:
  users:
    - username: berlin_user
      password: ***
      epg_timeshift: Europe/Berlin        # ✅ EPG in Berlin time zone
      epg_request_timeshift: -2:00      # ✅ Catchup shifted by -2h
```

---

##### Example 4: User in London, +3h Global, No Catchup Shift

**Scenario:** You're in London (UTC+0 or UTC+1 depending on DST). Your EPG is 3 hours behind. You want to catch up on
all EPG times.

```yaml
# config.yml
api_proxy:
  users:
    - username: london_user
      password: ***
      epg_timeshift: +3:00                # ✅ All EPG times +3 hours
      epg_request_timeshift: None          # ✅ Catchup uses client times as-is
```

---

##### Example 5: User in Sydney, Timezone for EPG, Catchup Unchanged

**Scenario:** You're in Sydney (UTC+10/UTC+11). You want EPG in Sydney time zone. Catchup should use exact times as
clients request.

```yaml
# config.yml
api_proxy:
  users:
    - username: sydney_user
      password: ***
      epg_timeshift: Australia/Sydney    # ✅ EPG in Sydney time zone
      epg_request_timeshift: None        # ✅ No catchup adjustment
```

---

#### Real-World Scenarios

##### Scenario 1: Watching EPG in Different Time Zone

**Problem:** Your provider's EPG shows programs in UTC time, but you're in Tokyo (UTC+9).

**Solution:** Use `epg_timeshift: Australia/Sydney` or `epg_timeshift: +9:00`.

**Result:** All EPG programs appear in Tokyo local time, making it easy to find what's on TV right now.

---

##### Scenario 2: Requesting Catchup for Specific Times

**Problem:** A client requests catchup from 14:00-16:00 (2pm-4pm), but you want to adjust this for your time zone.

**Setup:** `epg_request_timeshift: -1:00`

**When client requests:** `start=14:00&end=16:00`

**Tuliprox adjusts to:** `start=13:00&end=15:00` (shifted by -1 hour)

**Result:** Provider receives catchup request for 1pm-3pm (your local time).

---

##### Scenario 3: Same User Needs Different Shifts for Different Features

**Problem:** You want EPG in your local time zone, but catchup requests should use a different offset (or no offset at
all).

**Solution:** Configure different values for each field.

**Result:** XMLTV requests use one shift, XTream catchup uses another shift. Full flexibility!

---

#### Common Questions (FAQ)

##### Q: Can I leave both fields empty?

**A:** Yes! Both `epg_timeshift` and `epg_request_timeshift` are optional (`None`). When empty:

- EPG/EPG times remain unchanged
- Catchup times are exactly as requested by client
- No time shifting is applied

---

##### Q: What's the difference between `+2:00` and `Europe/Paris`?

**A:** Both are valid formats, but they work differently:

- `+2:00`: A fixed +2 hour offset. This is always +2 hours, regardless of Daylight Saving Time (DST).
- `Europe/Paris`: Uses the actual Paris time zone, which automatically handles DST (UTC+1 in winter, UTC+2 in summer).

**Recommendation:** Use timezone names (`Europe/Paris`) for locations with DST. Use fixed offsets (`+2:00`) when you
want a constant shift.

---

##### Q: Which field should I use if I don't know?

**A:** Start with `epg_timeshift`. This is the most common field and affects XMLTV/EPG requests, which are used by most
IPTV applications. Only configure `epg_request_timeshift` if you specifically need to adjust catchup time requests.

---

##### Q: Can I use both fields with different values?

**A:** Absolutely! This is the intended design. For example:

- `epg_timeshift: Europe/Berlin` (EPG in Berlin time)
- `epg_request_timeshift: -2:00` (Catchup shifted by -2 hours)

Each field affects only its specific use case, giving you complete control.

---

##### Q: How do negative timeshifts work?

**A:** Negative values shift times **backwards** in time.

**Example:** `epg_timeshift: -2:30`

If EPG shows a program at 20:00, it will appear at 17:30 to your client.

**Common use:** You're ahead of your provider's time zone and need to go back.

---

##### Q: What is the maximum/minimum timeshift I can set?

**A:** There is no hard limit in Tuliprox, but practical limits apply:

- **For fixed offsets:** Typically -12 to +14 hours (covering most global time differences)
- **For timezone names:** Any IANA timezone name (e.g., `Pacific/Honolulu` to `Etc/GMT+14`)

---

##### Q: Will timeshift affect recording/catchup?

**A:** Only `epg_request_timeshift` affects catchup requests. `epg_timeshift` only affects EPG/EPG program times and
does not modify actual stream or recording times.

---

##### Q: Do I need to restart Tuliprox after changing these settings?

**A:** No! Configuration changes are detected automatically and applied without restart. The new timeshift values will
be used for the next request.

---

#### Quick Reference

| I Want To...                         | Use This Field                | Format Example                                           |
|--------------------------------------|-------------------------------|----------------------------------------------------------|
| Shift all EPG times globally         | `epg_timeshift`               | `Europe/Paris` or `-2:00`                                |
| Adjust catchup time requests         | `epg_request_timeshift`       | `America/New_York` or `+1:30`                            |
| No time shifting                     | Leave both empty              | `None` or omit field                                     |
| Handle DST automatically             | Use timezone name             | `Europe/london`                                          |
| Constant offset regardless of DST    | Use fixed offset              | `+1:00`                                                  |
| EPG in local time, catchup different | Set different values for both | `epg_timeshift: Berlin` / `epg_request_timeshift: -1:00` |

---

#### Getting Help

If you're unsure which values to use:

1. **Check your local time zone** and compare with your IPTV provider's EPG
2. **Calculate the difference** in hours (e.g., "I'm 2 hours ahead of EPG")
3. **Set `epg_timeshift` to that value** if you want EPG adjusted
4. **Set `epg_request_timeshift`** only if you specifically need to adjust catchup requests
5. **Test with your IPTV app** to verify times appear correctly

For timezone names, see: [IANA Time Zone Database](https://en.wikipedia.org/wiki/List_of_tz_database_time_zones)

---

**Note:** These settings only affect EPG (Electronic Program Guide) times. They do not change when streams are actually
aired - that's controlled by your IPTV provider.

---

## 3. User Plans (`plans`)

Plans are reusable capability tiers. Instead of repeating limits per user, define a plan once and reference it
via the user's `plan` field. Plans can be managed in the Web UI (Config → API, edit mode) or directly in this file.

```yaml
plans:
  - name: basic
    output_clusters: [live]
    max_connections: 1
    filter: 'NOT Group ~ "^(VIP|PPV).*" AND Quality <= 3'
    comment: Live-only starter tier, FHD max, no premium groups
  - name: premium
    output_clusters: [live, vod, series]
    max_connections: 3

user:
  - target: main
    credentials:
      - username: joe
        password: secret
        plan: basic
      - username: vip
        password: secret2
        plan: premium
        max_connections: 5   # explicit user value overrides the plan
```

### Plan Parameters

| Parameter          | Type   | Required | Default | Technical Impact & Background                                                                                                                                                                                                                             |
|:-------------------|:-------|:--------:|:--------|:----------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------|
| `name`             | String |   Yes    |         | Unique plan identifier referenced by `user[].credentials[].plan`.                                                                                                                                                                                         |
| `output_clusters`  | List   |    No    | `None`  | Cluster tier (`live`, `vod`, `series`). Inherited by members that don't set their own `output_clusters`.                                                                                                                                                  |
| `max_connections`  | Int    |    No    | `0`     | Concurrent stream limit for members whose own `max_connections` is `0`/unset. Enforcement still requires `user_access_control: true`.                                                                                                                     |
| `soft_connections` | Int    |    No    | `0`     | Soft connection allowance inherited the same way.                                                                                                                                                                                                         |
| `filter`           | String |    No    | `None`  | Filter DSL expression restricting the content visible to plan members (e.g. group allow/deny lists, `Quality <= 3` caps). AND-combined with a member's own `filter` if both exist.                                                                        |
| `expiry`           | String |    No    | `None`  | Expiry for **new** users without an explicit `exp_date`: now + duration; `unlimited` = no expiry. Format see [Plan Durations](#plan-durations). Enforcement requires `user_access_control: true`.                                                         |
| `status`           | Enum   |    No    | `None`  | Default status (`Active`, `Trial`, `Expired`, `Banned`, `Disabled`, `Pending`) applied to **new** users without an explicit `status`. Enforcement requires `user_access_control: true`.                                                                   |
| `player_features`  | Block  | No       | `None`  | Player API features and DVR permissions for users on this plan (see [Player Features](#player-features-player_features)). Overridden by user settings field-by-field.                                                                                     |
| `comment`          | String |    No    | `None`  | Free-form description.                                                                                                                                                                                                                                    |

### Plan Durations

`expiry` takes one or more `<number><unit>` parts with the units in this order: `y` (years), `M` (months),
`w` (weeks), `d` (days), `h` (hours), `m` (minutes). Units are case-sensitive, each unit appears at most once, each
number is between 1 and 10000, and spaces are allowed between parts but not inside a part. Examples: `6h`, `30m`,
`1w`, `14d`, `2M`, `1y`, `1y 6M 10d`, `1y6M10d6h30m`. The expiry is computed in UTC: years and months by the
calendar (31 January + `1M` = end of February), then weeks, days, hours and minutes. `unlimited` (any case) creates
new users without an expiry date. Set `status` separately on the plan when new users should receive a default status.

### Player Features (`player_features`)

The optional `player_features` block configures player-facing convenience APIs (`/api/v1/me/*`) and DVR capabilities for
API proxy users. It can be set at the plan level, the user level, or both. Explicit user fields override plan fields
field-by-field, while unset fields inherit from the plan.

```yaml
api_proxy:
  plans:
    - name: family
      output_clusters: [live, vod, series]
      max_connections: 2
      player_features:
        api_enabled: true              # Allow Player API access (/api/v1/me/*); unset follows ui_enabled
        source_switch: true            # Allow manual failover source switching (MPEG-TS and HLS)
        joinable_streams: true         # Allow discovering running shared streams on the target
        recording: private             # none | read | private | shared
        private_recordings: true       # Allow private recordings and private rules (default true)
        recording_quota: 20GB   # 20 GiB personal DVR quota (optional, > 0)
        max_concurrent_recordings: 1   # Max concurrent overlapping recordings (optional, > 0)
        max_recording_rules: 10        # Max active recording rules for private/shared DVR (optional, > 0)
        free_shared_joins: true        # Join running shared streams when user connection limit is full
        max_free_shared_joins: 1       # Max free shared connections (optional, > 0)
        watch_progress: true           # Track and persist playback progress
        sync: true                     # End-to-end encrypted sync blob storage
        event_stream: true             # Real-time user event stream WebSocket
        plugin_rpc: true               # Call plugin functions offered to players
  user:
    - target: main
      credentials:
        - username: kid
          plan: family
          player_features:
            recording: read            # Overrides plan: read and stream existing recordings only
```

#### Player Feature Parameters

| Parameter                   | Type     | Default | Technical Impact & Background                                                                                                                                                                                     |
| :-------------------------- | :------- | :------ | :---------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `api_enabled`               | Bool     | `unset` | Enables or disables access to the Player API (`/api/v1/me/*`). When unset, inherits from the plan or follows the user's `ui_enabled`.                                                                             |
| `source_switch`             | Bool     | `false` | Enables `/api/v1/me/channels/{vid}/failover-members`, `/me/streams/{uid}/failover-members`, and manual switching via `POST /me/streams/{uid}/failover-switch` (TS & HLS).                                         |
| `joinable_streams`          | Bool     | `false` | Enables `GET /api/v1/me/streams/joinable`, listing running shared streams on the user's target that can be joined without consuming an extra provider connection.                                                 |
| `recording`                 | Enum     | `none`  | DVR capability tier: `none` (disabled), `read` (view, stream, download), `private` (create/manage own private recordings), `shared` (also create shared recordings).                                              |
| `private_recordings`        | Bool     | `true`  | Allows private recordings and enabled private rules; user overrides plan. `false` denies them (`403`), so `recording: shared` grants shared only. Existing private recordings stay manageable.                    |
| `recording_quota`           | ByteSize | `None`  | Personal storage quota for private recordings (e.g. `20GB` or `500MB`). Must be `> 0` when set. Evaluated between `quota.per_user` and global `default_private`.                                                  |
| `max_concurrent_recordings` | Int      | `None`  | Maximum overlapping active recordings for this user within the padded window. Must be `> 0` when set. Attached entries/clips do not consume slots or count toward this.                                           |
| `max_recording_rules`       | Int      | `10`    | Maximum recording rules per user, enforced on `POST /api/v1/recording/rules`. Only effective at recording level `private` or `shared`; `/api/v1/me/capabilities` omits the field at `none`/`read`. Must be `> 0`. |
| `free_shared_joins`         | Bool     | `false` | When `true`, joining an already-running shared stream does not count against `max_connections`, up to `max_free_shared_joins`.                                                                                    |
| `max_free_shared_joins`     | Int      | `1`     | Concurrent free shared stream connection limit when `free_shared_joins` is enabled. Must be `> 0`.                                                                                                                |
| `watch_progress`            | Bool     | `false` | When `true`, enables `GET`/`PUT`/`DELETE /api/v1/me/progress` to store and read playback positions per item. Progress is kept per user in the configuration directory.                                            |
| `sync`                      | Bool     | `false` | When `true`, enables `/api/v1/me/sync/*` for end-to-end encrypted sync blobs, stored per sync id under `<storage_dir>/sync/<sha256(sync id)>/`.                                                                   |
| `event_stream`              | Bool     | `false` | When `true`, enables the personal JSON event WebSocket at `GET /api/v1/me/events` (stream, failover, and recording events; at most four sockets per user).                                                        |
| `plugin_rpc`                | Bool     | `false` | When `true`, enables `POST /api/v1/me/plugins/{id}/rpc/{method}` for `audience: player` plugin methods (listed under `plugin_rpc` in `/api/v1/me/capabilities`); needs the Live cluster.                          |
| `music`                     | Bool     | `false` | When `true`, the user may use the Subsonic/OpenSubsonic music API under `/rest` (see [Music API](./music-api.md)). Unset on the user inherits the plan value; off only when neither the user nor the plan sets it.|
| `web_player`                | Bool     | `false` | When `true`, the user may use the web player page. Unset on the user inherits the plan value; off when neither the user nor the plan sets it.                                                                     |

Permissions for API users (`api:<username>`) are computed dynamically from `player_features` on every request. Updating `player_features`
in the configuration takes effect immediately upon hot reload without reissuing JWT tokens.

### Resolution Rules

- Explicit user value > plan value > global default. "Unset" means `output_clusters` omitted or `max_connections`/`soft_connections` at `0`.
- Filters combine as `(plan filter) AND (user filter)` — a user filter can only narrow the plan.
- Templates (`!NAME!`) are **not** available in api-proxy filters; write the expression inline.
- Plan `expiry` and `status` apply only at user creation (Web UI/API); existing users and YAML-defined users are not modified.
  After expiry the standard `exp_date` enforcement blocks the user; automatic downgrade to another plan is not supported.
- Plan changes take effect on config reload for YAML users and on the next load for database users; running streams are not interrupted.
- The content filter hides entries from playlists and stream lists, blocks direct stream access to filtered items,
  hides categories whose content is fully filtered out from the Xtream category actions, and removes hidden channels
  from the user's XMLTV output. The Web UI bouquet editor category list is not thinned.

---

&nbsp;

## Additional Information

### API Endpoints for Clients (Players)

After configuring the api-proxy, you can use these endpoints in players like TiviMate, IPTV Smarters, or VLC.

*(Replace `<host>:<port>` with your Server definition).*

**Xtream Codes API:**

```text
http://<host>:<port>/player_api.php?username=<USER>&password=<PASS>
http://<host>:<port>/player_api.php?token=<TOKEN>
```

**M3U Playlist URL:**

```text
http://<host>:<port>/get.php?username=<USER>&password=<PASS>
http://<host>:<port>/get.php?token=<TOKEN>
```

**XMLTV EPG URL:**

```text
http://<host>:<port>/xmltv.php?username=<USER>&password=<PASS>
```

Tuliprox also offers **REST-friendly aliases** in case restrictive firewalls or ISP blocks
target `.php` extensions. For the sake of simplicity, you can also use `token` in place of
the `username` and `password` combination on these endpoints:

- `/xtream` instead of `player_api.php`
- `/m3u` instead of `get.php`
- `/epg` instead of `xmltv.php`

**Recordings as a VOD category:**

A player that signs in as a playlist user with `player_features.recording` set to `read`, `private` or `shared`
also gets a `Recordings` category (`category_id` `2000000000`) in `get_vod_categories`. It lists the user's own
completed recordings and the shared ones their target and content filter allow, and they play through the normal
movie path `/movie/{user}/{pass}/{stream_id}.{ext}`. The category appears only while DVR is enabled globally and
the user's target has an Xtream output. Playing a recording occupies one of the user's `max_connections` slots
like a local library file. See the DVR operator guide for the visibility and id rules.

---

### Reverse Proxy in front of Tuliprox

If another proxy sits in front of Tuliprox (like Nginx or Traefik), you must ensure it forwards the
correct headers and that Tuliprox trusts it. Without these, Tuliprox's IP-based rate limiting, Geo-IP validation,
and connection kicking will see the proxy's internal IP instead of the actual client.

Forwarding headers only count from a trusted proxy. Without a `reverse_proxy.trusted_proxies` list, a
local proxy address counts as trusted. A proxy with a public address must be listed in
`reverse_proxy.trusted_proxies`, or its headers are ignored for the access checks and its clients are
checked by the proxy address. See [Trusted Proxies](./reverse-proxy.md#trusted-proxies-trusted_proxies).

#### Required Headers

Ensure your proxy forwards the following:

- `X-Real-IP`
- `X-Forwarded-For`

#### Example: Nginx

When using Nginx, ensure that buffering is disabled to prevent stream stuttering
or high memory usage on the proxy.

```nginx
location /tuliprox {
  rewrite ^/tuliprox/(.*)$ /$1 break;
  proxy_set_header X-Real-IP $remote_addr;
  proxy_set_header X-Forwarded-For $proxy_add_x_forwarded_for;
  proxy_set_header Host $http_host;
  proxy_pass http://<host>:<port>/;

  # ABSOLUTELY CRITICAL FOR VIDEO STREAMS:
  proxy_redirect off;
  proxy_buffering off;
  proxy_request_buffering off;
  proxy_cache off;
  tcp_nopush on;
  tcp_nodelay on;
}
```

#### Example: Traefik (Docker Labels)

You can use Traefik as a reverse proxy in front of your Tuliprox instance. This is especially useful for handling TLS
termination (HTTPS).

When using subdirectories (paths) instead of subdomains, you must ensure that Traefik
strips the prefix before forwarding the request. This allows Tuliprox to handle the
request as if it were at the root level (`/`).

⚠️ **Connection Note:** Ensure the path defined in your `config.yml` (under `server: external`)
matches the path you use in Traefik. If you set `path: tuliprox` in Tuliprox,
your clients must connect via `my-external-domain.com/tuliprox/...`.

**Configuration Strategy:**
In this example, we use two paths:

- `/tuliprox`: Used for the **Web-UI** and as the base for the `external` server definition.
- `/tv`: An optional **shorter alias** for API/Playlist access to keep M3U URLs compact.

```yaml
labels:
  - "traefik.enable=true"
  # Internal Tuliprox port
  - "traefik.http.services.tuliprox.loadbalancer.server.port=8901"

  # ----- HTTP (Port 80) -----
  - "traefik.http.routers.tuliprox.entrypoints=web"
  - "traefik.http.routers.tuliprox.rule=Host(`my-external-domain.com`) && (PathPrefix(`/tv`) || PathPrefix(`/tuliprox`))"

  # ----- HTTPS (Port 443) -----
  - "traefik.http.routers.tuliprox-secure.entrypoints=websecure"
  - "traefik.http.routers.tuliprox-secure.rule=Host(`my-external-domain.com`) && (PathPrefix(`/tv`) || PathPrefix(`/tuliprox`))"
  - "traefik.http.routers.tuliprox-secure.tls=true"
  - "traefik.http.routers.tuliprox-secure.tls.certresolver=myresolver"

  # ----- Middlewares -----
  # Strip prefixes so Tuliprox receives requests at root ("/")
  - "traefik.http.middlewares.tuliprox-strip.stripprefix.prefixes=/tv,/tuliprox"

  # Apply stripping and forward real client IPs
  - "traefik.http.routers.tuliprox.middlewares=tuliprox-strip@docker,forward-real-ip@file"
  - "traefik.http.routers.tuliprox-secure.middlewares=tuliprox-strip@docker,forward-real-ip@file"
```

> **Pro-Tip:** Ensure your Traefik static configuration (`entryPoints`) includes
> your Docker network range in `trustedIPs`. Otherwise, Traefik might strip the
> forwarded headers before they reach Tuliprox.
