# Player & Integration API

This guide is the developer companion to the OpenAPI description at
[`api/tuliprox-integration-api.openapi.yaml`](api/tuliprox-integration-api.openapi.yaml). It describes the integration
surface that a playlist user client needs: authentication, the personal player API, recordings, playback URLs, the
diagnostic stream headers, and the MCP player tools.

The audience is third-party developers who build IPTV player applications, set-top-box front ends, home automation,
or AI agents on top of tuliprox. Every route, field, enum value, status code, and header in this guide was verified
against the backend sources listed in the final report.

**Out of scope:** administrator APIs for configuration, users, plugins, panel access, system status, and stream
administration. They are documented in the [REST API Cookbook](./rest-api-cookbook.md) and the operator references.
A playlist user token cannot call them.

## 1. Overview

### What an integrator can build

A playlist user (a credential from `api_proxy.yml`) can build a client that:

- discovers its own plan features and limits at runtime;
- lists, monitors, and stops its own playback streams across devices;
- queries failover group members and switches the source of a running stream;
- finds running shared streams that can be joined without a new provider connection, including compatible streams
  started by other targets;
- splits an own shared stream off into a dedicated provider connection;
- searches the channels of its own playlist and reads their EPG;
- reads and writes its personal bouquet (category selection);
- creates, edits, cancels, and deletes its own DVR recordings;
- creates and deletes recurring weekly recording rules;
- stores and resumes watch progress per user;
- stores end-to-end encrypted sync blobs across devices;
- subscribes to a personal JSON event stream for stream, failover, and recording changes;
- plays, downloads, and (when available) thumbnails recording media;
- receives the recording snapshot over the WebSocket;
- uses the same operations as MCP tools from an AI agent.

### Base URL and `web_ui_path`

All REST routes in this guide live under the Web UI path. Let `BASE_URL` be `scheme://host:port` plus `web_ui_path`.
The path comes from `web_ui.path` in `config.yml`; the default (`/`, an empty value, or no `path`) means no prefix.

| `web_ui.path` | Token endpoint              | Player API                          | MCP endpoint         |
|:--------------|:----------------------------|:------------------------------------|:---------------------|
| unset or `/`  | `POST /auth/token`          | `GET /api/v1/me/capabilities`       | `POST /mcp`          |
| `admin`       | `POST /admin/auth/token`    | `GET /admin/api/v1/me/capabilities` | `POST /admin/mcp`    |
| `tuliprox`    | `POST /tuliprox/auth/token` | `GET /tuliprox/api/v1/me/streams`   | `POST /tuliprox/mcp` |

The WebSocket is `GET {BASE_URL}/ws`; playback routes (`player_api.php`, `get.php`, `live/`, `m3u-stream/`, ...) are
mounted at the server root and do **not** use `web_ui_path`. Xtream and M3U players read `BASE_URL` from the
`X-Tuliprox-Player-Api-Path` header (see [Base URL discovery](#base-url-discovery)).

### Prerequisites and access control

Player API routes (`/api/v1/me/*`), personal player event streams (`/api/v1/me/events`), and MCP player tools are
governed by dedicated Player API switches rather than being coupled to the Web UI bouquet editor switches.

The player API requires:

1. `web_ui.enabled: true` in `config.yml`. Without it the router root, including `/api/v1/me`, `/ws`, and `/mcp`,
   is not mounted.
2. Web UI authentication enabled: `web_ui.auth.enabled: true` with a non-empty `issuer` and `secret`. The token
   secret and authentication machinery reside here. With authentication disabled, `/auth/token` returns the internal
   no-auth token rather than an API user token.
3. Global Player API switch: `web_ui.player_api_enabled: Option<bool>`. When unset (`None`), it defaults to and follows
   `web_ui.user_ui_enabled` (default `true`). Setting `player_api_enabled: false` disables the Player API globally even
   if `user_ui_enabled` is true. The `/me` router is always mounted; requests with a disabled Player API answer `403 Forbidden`.
4. User Player API feature: `player_features.api_enabled: Option<bool>`. Evaluated with field-wise inheritance
   (`user.or(plan).unwrap_or(user.ui_enabled)`). When unset, it follows the user's `ui_enabled` (default `true`). Setting
   `api_enabled: false` denies Player API access for the user (`403 Forbidden`).
5. The user's target has an Xtream or M3U output in `source.yml`; otherwise channel, EPG, and playback data are empty
   or absent even though authentication succeeds.

`web_ui_path`, `web_ui.enabled`, `web_ui.auth.*`, `web_ui.user_ui_enabled`, and `web_ui.player_api_enabled` live in
`config.yml`. `ui_enabled` and `player_features` (including `api_enabled`) live in `api_proxy.yml`. Plans are defined in
`plans.yml` (legacy inline plans in `api_proxy.yml` are still accepted).

#### Access matrix

Access is divided into four distinct classes evaluated per request:

| Access class | Routes & tools | Required switch condition | Behavior when disabled |
| :--- | :--- | :--- | :--- |
| **Player routes** | `/api/v1/me/*`, `/api/v1/me/events` | Effective `player_features.api_enabled` AND effective `web_ui.player_api_enabled` | `403 Forbidden` |
| **MCP player tools** | MCP player tool catalog | Effective `player_features.api_enabled` AND effective `web_ui.player_api_enabled` | No tools listed (tool calls fail with "Unknown tool", not 403) |
| **Recording routes** | `/api/v1/recording/*`, `/library/recording/*` | Web UI allowed OR Player API allowed (`Any`) | `403 Forbidden` |
| **Web UI routes** | `/api/v1/user/*` (bouquets, categories), `/api/v1/me/settings` | `user.ui_enabled: true` AND `web_ui.user_ui_enabled: true` (`WebUi`) | `403 Forbidden`, also when `user_ui_enabled` is `false` at startup and `/api/v1/user/*` is not mounted |
| **Token login & refresh** | `POST /auth/token`, `POST /auth/refresh` | `user.ui_enabled: true` OR effective `user.api_enabled: true` | `403 Forbidden` |

#### Dedicated player-only user example

You can configure a player-only user who can sign in with an external IPTV player app to consume streams, switch failover
sources, and track playback progress without having access to the Web UI bouquet management interface:

```yaml
# config.yml
web_ui:
  enabled: true
  user_ui_enabled: true
  player_api_enabled: true
  path: /
  auth:
    enabled: true
    issuer: tuliprox
    secret: "change-me-to-a-long-random-value"
    token_ttl_mins: 30
```

```yaml
# plans.yml (legacy inline plans in api_proxy.yml are still accepted)
plans:
  - name: family
    output_clusters: [live, vod, series]
    max_connections: 2
    player_features:
      api_enabled: true
      source_switch: true
      joinable_streams: true
      recording: private

user:
  - target: main
    credentials:
      - username: living_room_tv
        password: player-secret-pass
        ui_enabled: false              # Disables Web UI bouquet editing (/api/v1/user/...)
        player_features:
          api_enabled: true             # Grants Player API access (/api/v1/me/...)
```

In this setup:

- `living_room_tv` successfully logs in via `POST /auth/token`.
- Calling `/api/v1/me/*` (capabilities, streams, source switches, events) succeeds.
- Calling `/api/v1/user/*` returns `403 Forbidden`.
- Note that a player-only user who signs into the Web UI in a browser sees 403 errors on Web UI pages
  because Web UI bouquet editing and user settings require `user.ui_enabled: true`.

```yaml
# config.yml
web_ui:
  enabled: true
  user_ui_enabled: true
  player_api_enabled: true
  path: /
  auth:
    enabled: true
    issuer: tuliprox
    secret: "change-me-to-a-long-random-value"
    token_ttl_mins: 30

mcp:
  enabled: true
  read_only: true
  player_tools: write
  allowed_origins:
    - https://player.example.com
  max_response_bytes: 262144
```

`mcp.player_tools` accepts `off`, `read`, or `write` and defaults to `off`; the endpoint itself is mounted only when
`mcp.enabled: true` and the Web UI is enabled. `mcp.read_only` applies to administrator tools only; player tools follow
`mcp.player_tools` and the caller's own features.

```yaml
# plans.yml (legacy inline plans in api_proxy.yml are still accepted)
plans:
  - name: family
    output_clusters: [live, vod, series]
    max_connections: 2
    player_features:
      api_enabled: true
      source_switch: true
      joinable_streams: true
      recording: private
      recording_quota: 20GB
      max_concurrent_recordings: 2
      max_recording_rules: 10
      free_shared_joins: true
      max_free_shared_joins: 1
      watch_progress: true
      event_stream: true
      sync: true

user:
  - target: main
    credentials:
      - username: alice
        password: example-password
        ui_enabled: true
        plan: family
        player_features:
          recording: shared
```

`player_features` is resolved field by field: an explicit user value wins, an unset user value inherits from the
referenced plan, and an unset plan value uses the built-in default (`false` for the booleans except
`private_recordings`, which defaults to `true`; `none` for `recording`; `1` for `max_free_shared_joins`; `10` for
`max_recording_rules`). Setting a numeric field to `0` is rejected while the configuration loads.

### Endpoint map

| Method   | Path                                             | Area               |
| :------- | :----------------------------------------------- | :----------------- |
| `POST`   | `/auth/token`                                    | Authentication     |
| `POST`   | `/auth/refresh`                                  | Authentication     |
| `GET`    | `/api/v1/me/capabilities`                        | Feature discovery  |
| `GET`    | `/api/v1/me/channels`                            | Channels           |
| `GET`    | `/api/v1/me/epg`                                 | EPG                |
| `GET`    | `/api/v1/me/live/groups`                         | Web player live    |
| `GET`    | `/api/v1/me/live/channels`                       | Web player live    |
| `GET`    | `/api/v1/me/live/guide`                          | Web player live    |
| `GET`    | `/api/v1/me/shelf/favourites`                    | Web player shelf   |
| `PUT`    | `/api/v1/me/shelf/favourites/{kind}/{vid}`       | Web player shelf   |
| `DELETE` | `/api/v1/me/shelf/favourites/{kind}/{vid}`       | Web player shelf   |
| `GET`    | `/api/v1/me/shelf/teams`                         | Web player shelf   |
| `PUT`    | `/api/v1/me/shelf/teams/{id}`                    | Web player shelf   |
| `DELETE` | `/api/v1/me/shelf/teams/{id}`                    | Web player shelf   |
| `GET`    | `/api/v1/me/shelf/continue`                      | Web player shelf   |
| `GET`    | `/api/v1/me/catalog/movies/groups`               | Catalog            |
| `GET`    | `/api/v1/me/catalog/series/groups`               | Catalog            |
| `GET`    | `/api/v1/me/catalog/movies`                      | Catalog            |
| `GET`    | `/api/v1/me/catalog/series`                      | Catalog            |
| `GET`    | `/api/v1/me/catalog/movies/newest`               | Catalog            |
| `GET`    | `/api/v1/me/catalog/series/newest`               | Catalog            |
| `GET`    | `/api/v1/me/catalog/movies/{virtual_id}/related` | Catalog            |
| `GET`    | `/api/v1/me/catalog/series/{virtual_id}/related` | Catalog            |
| `GET`    | `/api/v1/me/catalog/movies/{virtual_id}`         | Catalog            |
| `GET`    | `/api/v1/me/catalog/series/{virtual_id}`         | Catalog            |
| `GET`    | `/api/v1/me/search`                              | Search             |
| `GET`    | `/api/v1/me/streams`                             | Own streams        |
| `GET`    | `/api/v1/me/streams/joinable`                    | Shared streams     |
| `DELETE` | `/api/v1/me/streams/{uid}`                       | Own streams        |
| `GET`    | `/api/v1/me/streams/{uid}/failover-members`      | Failover           |
| `POST`   | `/api/v1/me/streams/{uid}/failover-switch`       | Failover           |
| `POST`   | `/api/v1/me/streams/{uid}/split`                 | Own streams        |
| `GET`    | `/api/v1/me/channels/{vid}/failover-members`     | Failover           |
| `GET`    | `/api/v1/me/events`                              | Events (WebSocket) |
| `POST`   | `/api/v1/me/plugins/{id}/rpc/{method}`           | Plugin functions   |
| `GET`    | `/api/v1/me/progress`                            | Watch progress     |
| `DELETE` | `/api/v1/me/progress`                            | Watch progress     |
| `GET`    | `/api/v1/me/progress/{kind}/{item_id}`           | Watch progress     |
| `PUT`    | `/api/v1/me/progress/{kind}/{item_id}`           | Watch progress     |
| `POST`   | `/api/v1/me/progress/{kind}/{item_id}`           | Watch progress     |
| `DELETE` | `/api/v1/me/progress/{kind}/{item_id}`           | Watch progress     |
| `GET`    | `/api/v1/me/sync/{id}`                           | Sync               |
| `PUT`    | `/api/v1/me/sync/{id}`                           | Sync               |
| `DELETE` | `/api/v1/me/sync/{id}`                           | Sync               |
| `DELETE` | `/api/v1/me/sync/{id}/device`                    | Sync               |
| `GET`    | `/api/v1/me/sync/{id}/devices`                   | Sync               |
| `DELETE` | `/api/v1/me/sync/{id}/devices/{slot}`            | Sync               |
| `GET`    | `/api/v1/user/playlist/categories`               | Bouquet            |
| `GET`    | `/api/v1/user/playlist/bouquet`                  | Bouquet            |
| `POST`   | `/api/v1/user/playlist/bouquet`                  | Bouquet            |
| `POST`   | `/api/v1/recording/requests`                     | Recordings         |
| `PATCH`  | `/api/v1/recording/requests/{id}`                | Recordings         |
| `DELETE` | `/api/v1/recording/requests/{id}`                | Recordings         |
| `POST`   | `/api/v1/recording/requests/{id}/cancel`         | Recordings         |
| `POST`   | `/api/v1/recording/conflicts/preview`            | Recordings         |
| `GET`    | `/api/v1/recording/availability`                 | Recordings         |
| `GET`    | `/api/v1/recording/rules`                        | Recording rules    |
| `POST`   | `/api/v1/recording/rules`                        | Recording rules    |
| `PATCH`  | `/api/v1/recording/rules/{id}`                   | Recording rules    |
| `DELETE` | `/api/v1/recording/rules/{id}`                   | Recording rules    |
| `GET`    | `/api/v1/library/recording/playback/{uuid}`      | Recording media    |
| `GET`    | `/api/v1/library/recording/download/{uuid}`      | Recording media    |
| `GET`    | `/api/v1/library/recording/thumbnail/{uuid}`     | Recording media    |
| `GET`    | `/ws`                                            | Recording snapshot |
| `POST`   | `/mcp`                                           | MCP player tools   |

## 2. Authentication

Playlist users authenticate with their Xtream credentials against the same token endpoint as Web UI users.

### Sign in

```bash
BASE_URL="http://localhost:8901"
USERNAME="alice"
PASSWORD="example-password"

TOKEN=$(curl -s -X POST "$BASE_URL/auth/token" \
    -H 'Content-Type: application/json' \
    -d "{\"username\":\"$USERNAME\",\"password\":\"$PASSWORD\"}" | jq -r '.token')
```

Request body:

```json
{
  "username": "alice",
  "password": "example-password"
}
```

Response (`200 OK`):

```json
{
  "token": "eyJhbGciOiJIUzI1NiIsInR5cCI6IkpXVCJ9.example.payload.signature",
  "username": "alice"
}
```

The token is an HS256 JWT with the configured issuer, the subject `api:<username>`, and the role `API_USER`. It carries
no permissions of its own: every request recomputes the effective permissions from the live `player_features`, so a
configuration reload changes what the token can do without a new sign-in.

The response has no `exp` field. The lifetime is `web_ui.auth.token_ttl_mins` (default `30` minutes). Read `exp` from the
JWT payload if you need to refresh proactively.

### Use the token

```bash
curl -s "$BASE_URL/api/v1/me/capabilities" -H "Authorization: Bearer $TOKEN" | jq .
```

### Refresh

`POST /auth/refresh` takes the old token in the `Authorization` header, without a body, and returns a new
token response (`{"token":"...","username":"..."}`).

```bash
TOKEN=$(curl -s -X POST "$BASE_URL/auth/refresh" \
    -H "Authorization: Bearer $TOKEN" | jq -r '.token')
```

Refresh fails with `401` when the token is invalid, expired, revoked, or belongs to a user that no longer exists. It
fails with `403` when the user still exists but neither `ui_enabled` nor effective `api_enabled` is true, or when their configured
`network_access` rules deny the client IP. A password change on a Web UI user also
invalidates the old token; playlist user tokens carry no password version and are not affected by Web UI passwords.

### Network access rules

The user's `network_access` rules (allowed networks and countries) apply to sign-in (`POST /auth/token`), refresh
(`POST /auth/refresh`), and every request with the token: `/api/v1/me/*`, the event WebSocket, recordings, user
settings, MCP, and the recording snapshot on `{BASE_URL}/ws`. From a network the rules do not allow, the answer is
`403 Forbidden`. On `/ws` a snapshot request answers `RecordingWsError` with code `recording_forbidden` and serves no
data. Do not retry: the same address keeps being denied.

### Error semantics

| Status | Header                      | Body                                                                      | Meaning                                                                               | Client action                    |
|:-------|:----------------------------|:--------------------------------------------------------------------------|:--------------------------------------------------------------------------------------|:---------------------------------|
| `200`  | ---                         | `{"token":"...","username":"..."}`                                        | Sign-in or refresh succeeded                                                          | Store the token                  |
| `401`  | `WWW-Authenticate: Bearer`  | empty (sign-in) or text (authenticated request)                           | Wrong credentials, invalid or expired token                                           | Sign in again                    |
| `401`  | `X-Token-Refresh: required` | text: `token was issued for an older permission schema; refresh required` | Token schema is stale                                                                 | Call `/auth/refresh`, then retry |
| `403`  | ---                         | empty (sign-in) or text `principal does not have the required role`       | Correct principal, but network rules, Web UI access, or permission deny it            | Show message, do not retry       |
| `429`  | `Retry-After: <seconds>`    | empty                                                                     | Sign-in throttled after repeated failures                                             | Wait, then retry                 |

`X-Token-Refresh: required` is sent **only** for a stale permission schema or a missing `subject_id`. Those two cases
are recoverable with a refresh. A revoked token, a changed password, or an invalid signature is a plain `401` and
requires a new sign-in.

At the authentication layer, a principal that is authenticated but lacks the role or permission gets `403`, never `401`.
Routes that hide an item return `404` instead (for example a foreign stream).

## 3. Feature discovery

### Base URL discovery

A player that connects with Xtream or M3U credentials knows only the playlist host. The Player API is mounted under
`web_ui.path`, so the server advertises its base path prefix (`/<web_ui.path>`, or `/` without a path) in both Xtream
and M3U endpoints:

#### Xtream account info

`player_api.php` (`action=get_account_info` or no `action`) advertises the path in the
`X-Tuliprox-Player-Api-Path` response header (exposed through CORS):

```text
X-Tuliprox-Player-Api-Path: /ui
```

The JSON body holds only the fields of the Xtream API. Its former field `server_info.player_api_path` is gone.

- `web_ui.path: ui` gives `/ui`; an empty path gives `/`.
- The header is left out when the Web UI or web authentication is disabled, or when the Player API is disabled
  globally or for the user.
- Base URL: the URL you used for `player_api.php`, without `/player_api.php`, plus the path without a trailing
  slash. `https://proxy.example.com/player_api.php` gives `https://proxy.example.com/ui/auth/token`; behind a reverse
  proxy prefix, `https://host/tuliprox/player_api.php` gives `https://host/tuliprox/ui/auth/token`. For `/`, append
  nothing.

#### M3U playlist download

M3U playlist downloads (`get.php`, `apiget`, `m3u`) advertise the same path in two ways:

1. In the `#EXTM3U` header as attribute `x-tuliprox-player-api="<path>"`, after `url-tvg` and `x-tvg-url` when an
   EPG URL exists:

   ```text
   #EXTM3U url-tvg="https://..." x-tvg-url="https://..." x-tuliprox-player-api="/ui"
   #EXTM3U x-tuliprox-player-api="/ui"
   ```

2. In the HTTP response header `X-Tuliprox-Player-Api-Path: <path>` (exposed through CORS).

The names differ on purpose (`x-tuliprox-player-api` in the playlist, `X-Tuliprox-Player-Api-Path` as HTTP header);
read the one your client sees. The path contains only `A-Z a-z 0-9 . _ ~ / -`; a `web_ui.path` with other characters
is not advertised. The attribute and header use the exact same value and conditions as the Xtream header (`/ui` for
`web_ui.path: ui`, `/` without a path; omitted when the Web UI, web auth, or user Player API is disabled).

To derive the Base URL from an M3U playlist URL, strip the `/get.php`, `/apiget`, or `/m3u` path portion (and query string) and
append the path without a trailing slash (for `/`, append nothing). For example,
`https://proxy.example.com/get.php?username=alice&password=secret` with path `/ui` yields
`https://proxy.example.com/ui/auth/token`; behind a reverse proxy prefix,
`https://host/tuliprox/get.php?...` yields `https://host/tuliprox/ui/auth/token`.

#### Conditional list downloads (ETag)

The playlist lists support conditional requests. A `200` answer carries a weak `ETag` (for example
`ETag: W/"9f2c..."`) and `Cache-Control: private, no-cache`. Send the tag back unchanged:

```http
GET /get.php?username=alice&password=secret HTTP/1.1
Host: proxy.example.com
If-None-Match: W/"9f2c..."
```

When the list did not change, the server answers `304 Not Modified` with no body and the same `ETag`,
`Cache-Control`, and (for M3U downloads) `X-Tuliprox-Player-Api-Path` headers. The check runs after
authentication, network access, and permission checks, so a wrong password never gets a `304`. Only `GET`
and `HEAD` can be answered with `304`; `POST` always downloads the list. `If-None-Match` accepts a list of
tags, `*`, and weak or strong form; the comparison is weak.

Covered lists:

- M3U downloads (`get.php`, `apiget`, `m3u`);
- Xtream `get_live_streams`, `get_vod_streams`, `get_series` and their category lists
  (`get_live_categories`, `get_vod_categories`, `get_series_categories`);
- the broadcast guide in `xmltv.php` (the M3U view, including `output=m3u`).

The tag is a fingerprint of everything the list is built from: the playlist and guide database files
(with their sorted index and write-ahead log), the category files, the user's bouquet and category order
files, the target, user name, password, and body-changing parameters (`category_id`, `type`, `output`),
plus the live configuration. A playlist update, a guide update, a changed bouquet or category order, a
changed user or password, or a configuration change all produce a new tag. Every process start also
invalidates all tags, so after a restart each client downloads its lists once more. A list read from a
file that changed less than two seconds ago gets no tag on that answer.

Not covered, because the body depends on the clock or on state outside the listed files. These answer
without an `ETag`, exactly as before:

- live lists with VOD replay (`get_live_streams` on a target with VOD catch-up channels);
- VOD lists and VOD categories when recordings are listed for the user;
- video and series lists of a target with `use_memory_cache: true` when they are served from RAM
  (metadata resolve can change them without a playlist publication);
- the Xtream guide view of `xmltv.php` (replay flags depend on the current time);
- error answers, empty fallback answers, and `204`.

One accepted shortcut: logo and icon links are classified through DNS (public links stay direct, private
links are proxied). A changed DNS answer alone does not change the tag; the link is renewed with the next
playlist update or restart. The tag is weak because the same list may be compressed or rewired by a
reverse proxy.

#### Delta updates

A client that keeps the lists in its own database can ask for the changes since its last download instead of the whole
list. It sends `A-IM: item-delta` together with `If-None-Match` and gets `304`, `226 IM Used` with the changed and
removed items, or the full list. This works for `get_live_streams`, `get_vod_streams` and `get_series` without
`category_id`, also with `use_memory_cache: true`, and the tags survive a restart. The server creates a small file per
list on the first such request, about 30 bytes per item.

See [Delta Updates for Playlists](player-api-delta.md) for the format, the rules and sample code.

### Feature capabilities

Start every client with `GET /api/v1/me/capabilities` and derive the UI from the answer. Do not hard-code a plan.

```bash
curl -s "$BASE_URL/api/v1/me/capabilities" -H "Authorization: Bearer $TOKEN" | jq .
```

```json
{
  "source_switch": true,
  "joinable_streams": true,
  "recording": "private",
  "recording_quota_bytes": 21474836480,
  "max_concurrent_recordings": 2,
  "max_recording_rules": 10,
  "free_shared_joins": true,
  "max_free_shared_joins": 1,
  "watch_progress": true,
  "event_stream": true,
  "sync": true,
  "sync_path": "/api/v1/me/sync",
  "stream_split": true,
  "effective_permissions": ["recording.read", "recording.create", "recording.manage", "recording.delete"],
  "max_connections": 2,
  "active_connections": 1,
  "shared_joins": 0,
  "free_shared_joins_in_use": 0,
  "share_live_streams": true,
  "source_switch_protocols": ["ts", "hls"],
  "recording_enabled": true,
  "private_recordings": true,
  "plugin_rpc": [{ "plugin": "matchday", "method": "get-player-events" }],
  "web_player": false
}
```

| Field                       | Type                             | Meaning                                                                                       |
| :-------------------------- | :------------------------------- | :-------------------------------------------------------------------------------------------- |
| `source_switch`             | bool                             | Failover member listing and manual switching are allowed                                      |
| `joinable_streams`          | bool                             | The joinable shared stream endpoint is allowed, including compatible streams of other targets |
| `recording`                 | `none`/`read`/`private`/`shared` | Effective DVR level                                                                           |
| `recording_quota_bytes`     | integer, omitted when unset      | Configured personal private-recording quota                                                   |
| `max_concurrent_recordings` | integer, omitted when unset      | Configured concurrent recording limit                                                         |
| `max_recording_rules`       | integer, omitted when unset      | Per-user rule limit enforced on create (omitted when recording level is `none` or `read`)     |
| `free_shared_joins`         | bool                             | Free shared joins are allowed                                                                 |
| `max_free_shared_joins`     | integer                          | Maximum concurrent free shared joins                                                          |
| `watch_progress`            | bool                             | Playback progress storage under `/api/v1/me/progress` is allowed                              |
| `event_stream`              | bool                             | The personal event WebSocket `/api/v1/me/events` is allowed                                   |
| `sync`                      | bool                             | End-to-end encrypted sync storage under `/api/v1/me/sync` is allowed                          |
| `sync_path`                 | string, omitted when disabled    | Base path for sync (`{web_ui_path}/api/v1/me/sync`), present only when enabled                |
| `stream_split`              | bool                             | `POST /api/v1/me/streams/{uid}/split` is allowed: `source_switch`, signed in as the user      |
| `effective_permissions`     | string array                     | Permission names implied by `recording` (see the DVR table)                                   |
| `max_connections`           | integer                          | Connection limit; `0` means unlimited                                                         |
| `active_connections`        | integer                          | Counted connections right now                                                                 |
| `shared_joins`              | integer                          | Shared streams the user is currently attached to                                              |
| `free_shared_joins_in_use`  | integer                          | Free shared joins in use right now                                                            |
| `share_live_streams`        | bool                             | Live streams of this target are currently shared by the server                                |
| `source_switch_protocols`   | string array                     | Protocols that support a switch; currently always `["ts", "hls"]`                             |
| `recording_enabled`         | bool                             | The DVR is enabled globally (`video.recording.enabled`)                                       |
| `private_recordings`        | bool                             | Private recordings and private rules allowed (default `true`)                                 |
| `plugin_rpc`                | array of `{plugin, method}`      | Callable player plugin functions; empty when `plugin_rpc` is off or Live is denied            |
| `web_player`                | bool                             | Web player page access allowed (`player_features.web_player`, default `false`)                |

Branch on the values rather than on assumptions:

```js
const caps = await api.get("/api/v1/me/capabilities");

showSourceSwitch = caps.source_switch;
showJoinable = caps.joinable_streams;

const dvrVisible = caps.recording_enabled && caps.recording !== "none";
const canCreate = caps.effective_permissions.includes("recording.create");
const canCreatePrivate = canCreate && caps.private_recordings;
const canShare = caps.effective_permissions.includes("recording.share");
const canUseRules = dvrVisible && caps.max_recording_rules !== undefined;

showResume = caps.watch_progress;
showLiveEvents = caps.event_stream;
showSync = caps.sync; // use caps.sync_path as the base path
showSplit = caps.stream_split;
// Only offer a plugin integration (for example sports) when the host lists it.
const sportsRpc = caps.plugin_rpc.find((entry) => entry.plugin === "matchday");
showSports = sportsRpc !== undefined;

const atLimit = caps.max_connections > 0 && caps.active_connections >= caps.max_connections;
const mayFreeJoin = caps.free_shared_joins && caps.free_shared_joins_in_use < caps.max_free_shared_joins;
```

`effective_permissions` is derived from the DVR level only. A playlist user never receives `playlist.read`,
`playlist.write`, or any administrator permission. Do not test for those names on a player token.

## 4. Player API areas

All HTTP routes in this section require `Authorization: Bearer <token>` and answer `401`/`403` as described in
section 2. The recording WebSocket (section 4.7) authenticates with an in-band `Auth` message instead; the event
WebSocket (section 4.12) accepts the Bearer token at the upgrade and an in-band `auth` message otherwise. Unless a route
says otherwise, the body of an error is a plain-text stable code (for example `feature_disabled`).

### 4.1 Active streams

#### List own streams

```bash
curl -s "$BASE_URL/api/v1/me/streams" -H "Authorization: Bearer $TOKEN" | jq .
```

```json
[
  {
    "uid": 104,
    "virtual_id": 1042,
    "group_virtual_id": 9001,
    "member_vid": 2001,
    "title": "Sports 1 HD",
    "item_type": "Live",
    "protocol": "ts",
    "shared": true,
    "session_active": true,
    "started_at": 1763678400,
    "user_agent": "ExamplePlayer/1.0"
  }
]
```

| Field              | Type    | Notes                                                                                |
|:-------------------|:--------|:-------------------------------------------------------------------------------------|
| `uid`              | integer | Stable stream id; use it in `DELETE` and the failover routes                         |
| `virtual_id`       | integer | Playlist id of the stream                                                            |
| `group_virtual_id` | integer | Present for a failover group; omitted otherwise                                      |
| `member_vid`       | integer | Active group member; omitted for non-group streams or before binding                 |
| `title`            | string  | Channel title                                                                        |
| `item_type`        | string  | `Live`, `LiveHls`, `LiveDash`, `Video`, `Series`, and other playlist item types      |
| `protocol`         | string  | `ts`, `hls`, or `dash`                                                               |
| `shared`           | bool    | The stream is shared with other viewers                                              |
| `session_active`   | bool    | `false` while the stream is preserved between HLS requests                           |
| `started_at`       | integer | Unix seconds                                                                         |
| `user_agent`       | string  | User agent of the client that opened the stream                                      |
| `session_token`    | string  | Opaque session token, omitted when the server has none; never use it as a credential |

Only the caller's streams are returned. Another user's `uid` is indistinguishable from a missing one.

#### Matching own streams

Several devices often share one login, so `virtual_id` and user agent cannot tell which listed stream is yours. Every
direct live MPEG-TS response (Xtream `/live/...`, M3U `/m3u-stream/live/...`) carries `X-Tuliprox-Stream-Uid` for a
user with Player API access. Its value is the `uid` of this connection in `GET /api/v1/me/streams`.

1. Open the live stream and keep the `X-Tuliprox-Stream-Uid` value.
2. To stop playback for good, close the connection and call `DELETE /api/v1/me/streams/{uid}`. The slot is free at
   once, so the server does not have to detect the closed socket.
3. Use the same `uid` for `POST /api/v1/me/streams/{uid}/split` and the failover routes.

A reconnect opens a new connection with a new `uid`; read the header again. VOD, series, catch-up, and recording
responses carry no header.

HLS playlists carry no `X-Tuliprox-Stream-Uid`: the connection, and with it the `uid`, exists only after the first
segment request. An HLS client finds its stream in `GET /api/v1/me/streams` by `virtual_id` and `protocol` once
playback runs; the `uid` stays stable across manifest and segment polls.

#### Stop an own stream

```bash
curl -s -X DELETE "$BASE_URL/api/v1/me/streams/104" -H "Authorization: Bearer $TOKEN"
```

`204 No Content` releases the connection slot immediately. `404` means the stream does not exist or belongs to another
user. For HLS the session is terminated under a transition guard; the next segment poll receives the
`hls_session_or_lease_expired` fallback. With `player_features.event_stream: true` the caller's event socket receives
`{"type":"stream_ended","uid":104,"virtual_id":1042,"reason":"stopped"}`.

#### Client-generated playback ID

When opening a stream at `max_connections` (or switching channels faster than TCP teardown completes), a player with
effective Player API access can supply its own per-playback identifier on stream requests:

- Primary request header: `X-Tuliprox-Playback-Id: <id>`
- Fallback request header (for Apple AVPlayer): `X-Playback-Session-Id: <id>`

Both header names are matched case-insensitively. Values must consist of **1-128 visible ASCII characters**
(`0x21..=0x7E`, no whitespace, control characters, or non-ASCII bytes). Missing, empty, oversized, or malformed values
are ignored, and standard `max_connections` enforcement applies unchanged. The headers are also ignored for users
without effective Player API access and for internal recording proxy users.

When an incoming stream request carries a valid playback ID that matches an existing active or preserved connection or
session of the **same user**, the existing connection is ended immediately, performing the same cleanup, provider slot
release, and `stream_ended` (`reason: "stopped"`) emission as `DELETE /api/v1/me/streams/{uid}`, and the new request is
admitted without counting the replaced connection against `max_connections`:

- **Cross-user isolation**: The same playback ID sent by a different user has no effect on other users.
- **Shared streams**: Replacing a shared stream subscriber ends only that subscriber; the shared upstream producer and
  any other listeners keep streaming.
- **HLS**: Supplying the ID on follow-up `/hls/...` manifest and segment requests reuses the existing session without
  replacing itself; sending a new HLS entry request (`.m3u8`) with the same ID replaces the previous session.
- **Unsupported paths**: Not applied in `redirect` proxy mode (where playback connects directly to the upstream provider
  rather than proxied stream admission) or on `/api/v1/*` recording media download routes.

### 4.2 Failover members and manual switch

Both member routes and the switch require `player_features.source_switch: true`; otherwise they answer
`403 feature_disabled`.

#### Members of a channel, before playback

```bash
curl -s "$BASE_URL/api/v1/me/channels/9001/failover-members" \
    -H "Authorization: Bearer $TOKEN" | jq .
```

```json
{
  "group_name": "Sports 1",
  "members": [
    {
      "member_vid": 2001,
      "index": 0,
      "title": "Sports 1 HD",
      "has_archive": true,
      "current": false,
      "health": {
        "state": "ok",
        "resolution": "P1080",
        "video_codec": "H264",
        "bitrate_kbps": 5500,
        "qos_24h": 92,
        "qos_7d": 88
      }
    },
    {
      "member_vid": 2002,
      "index": 1,
      "title": "Sports 1 Backup",
      "has_archive": false,
      "current": false,
      "health": {
        "state": "ok"
      }
    }
  ]
}
```

`current_member_vid` is omitted when unknown, and each member's `current` is `false` in this variant. The response is
redacted: it never contains input names, provider ids, or upstream stream ids.

Status codes: `200`, `403 feature_disabled`, `404` (empty body) when the virtual id is not a failover group, is not in the caller's
target, or is hidden by the user's content filter.

#### Members of a running stream

```bash
curl -s "$BASE_URL/api/v1/me/streams/104/failover-members" \
    -H "Authorization: Bearer $TOKEN" | jq .
```

```json
{
  "group_name": "Sports 1",
  "current_member_vid": 2001,
  "members": [
    {
      "member_vid": 2001,
      "index": 0,
      "title": "Sports 1 HD",
      "has_archive": true,
      "current": true,
      "health": {
        "state": "ok",
        "resolution": "P1080",
        "video_codec": "H264",
        "bitrate_kbps": 5500,
        "qos_24h": 92,
        "qos_7d": 88
      }
    },
    {
      "member_vid": 2002,
      "index": 1,
      "title": "Sports 1 Backup",
      "has_archive": false,
      "current": false,
      "health": {
        "state": "ok"
      }
    }
  ]
}
```

Same shape, with `current_member_vid` set when the server knows the member and `current: true` on that member.
Status codes: `200`, `400` (plain text `not a failover group stream` or `manual switch only supported for live streams`),
`403 feature_disabled`, `404` (plain text `stream not found` or `target not found`).

#### Member health and quality

Each member in the failover list carries an optional `health` object describing real-time quality and
circuit breaker status:

| Field              | Type                              | Description                                                                                            |
|:-------------------|:----------------------------------|:-------------------------------------------------------------------------------------------------------|
| `state`            | `ok`, `degraded`, `failing`       | Operational state derived from circuit breaker and QoS metrics                                         |
| `resolution`       | string, omitted when unknown      | Video resolution tier: `Unknown`, `SD`, `P720`, `P1080`, `P1440`, `P2160`, `P4320` (`Unknown` omitted) |
| `video_codec`      | string, omitted when unknown      | Video codec: `Other`, `H264`, `H265`, `MPEG4`, `VC1`, `AV1` (`Other` omitted)                          |
| `bitrate_kbps`     | integer, omitted when unknown     | Video stream bitrate in kbps from stream probe inspection                                              |
| `qos_24h`          | integer, omitted when unknown     | 24-hour rolling Quality of Service score (`0..100`)                                                    |
| `qos_7d`           | integer, omitted when unknown     | 7-day rolling Quality of Service score (`0..100`)                                                      |
| `retry_after_secs` | integer, omitted when not failing | Remaining backoff seconds before retry (present only when `state` is `failing`)                        |

State derivation:

- **`failing`**: The member's circuit breaker is in `Open` state due to repeated consecutive connection failures.
  `retry_after_secs` carries the remaining backoff duration (rounded up to the nearest whole second) before the circuit
  transitions to half-open.
- **`degraded`**: The circuit breaker is probing (a probe request is actively being attempted), counting failures
  (failure count `n > 0`), or the QoS observation detects a failure streak (`failure_streak >= 2`).
- **`ok`**: The circuit breaker is closed, no failures are recorded, and the QoS failure streak is below 2.

QoS scores (rolling scores `qos_24h` and `qos_7d`, confidence, and successive failure streak) survive a server restart
and are restored from storage on startup. In contrast, probe media metrics (resolution, video codec, bitrate) and circuit breaker
state are maintained in memory only and reset when the server restarts.

#### Switch the source

```bash
curl -s -X POST "$BASE_URL/api/v1/me/streams/104/failover-switch" \
    -H "Authorization: Bearer $TOKEN" \
    -H "Content-Type: application/json" \
    -d '{"member_vid":2002}'
```

Request body: `{"member_vid": 2002}`.

| Status | Body / header                                                                                                                    | Meaning                                                    |
|:-------|:---------------------------------------------------------------------------------------------------------------------------------|:-----------------------------------------------------------|
| `200`  | empty                                                                                                                            | The new member binding is published                        |
| `400`  | `member not in group`                                                                                                            | `member_vid` is not a member of this group                 |
| `400`  | `not a failover group stream` / `manual switch only supported ...`                                                               | The stream is not a live group stream                      |
| `403`  | `feature_disabled`                                                                                                               | `source_switch` is off                                     |
| `404`  | `stream not found` / `target not found`                                                                                          | Unknown or foreign stream                                  |
| `409`  | `switch_in_progress`                                                                                                             | A switch is already running for this stream                |
| `409`  | `shared_stream_switch_refused`                                                                                                   | Other viewers are attached; an exclusive switch is refused |
| `429`  | `switch_cooldown`, `Retry-After: <seconds>`                                                                                      | A switch was attempted within the 2-second cooldown        |
| `502`  | `driver failure`, `playback session not active`, `origin runtime not available`, `session token missing`, `legacy switch failed` | The backend could not perform the handoff                  |

The cooldown is two seconds per stream. Two switches within it are refused by the switch itself, with the same rule
as the admin switch route. A switch within two seconds after `POST /api/v1/me/streams/{uid}/split` is refused as well.
`Retry-After` is at least `1`. A `409 shared_stream_switch_refused` means the stream is shared and another viewer would be affected;
retrying does not help until the stream is no longer shared.

An HLS client observes a successful switch on its next manifest poll: the manifest contains an `#EXT-X-DISCONTINUITY`
tag and an increased `#EXT-X-DISCONTINUITY-SEQUENCE`. Keep the playback pipeline; do not reset it.

### 4.3 Joinable shared streams and free joins

```bash
curl -s "$BASE_URL/api/v1/me/streams/joinable" -H "Authorization: Bearer $TOKEN" | jq .
```

```json
[
  {
    "virtual_id": 1042,
    "title": "Sports 1 HD",
    "logo": "https://example.com/logos/sports1.png",
    "category": "Sports",
    "protocol": "ts",
    "requires_free_slot": false
  }
]
```

The route requires `player_features.joinable_streams: true` and answers `403 feature_disabled` otherwise. It lists
running shared streams that pass the caller's content filter and item-type permissions. Usernames and viewer counts are
never included.

Besides streams of the caller's own target, the list also contains compatible streams started by **other targets**:

- The caller's target must publish the same provider item (same input and upstream URL, matched through the target's
  provider UUID index), so playing the returned `virtual_id` really joins that stream.
- Only single-source streams qualify. Group streams of another target are not listed, because group membership keys are
  target-scoped and playback would not join them.
- `virtual_id`, `title`, `logo`, and `category` always come from the caller's target; no foreign target name, provider
  id, or virtual id is exposed.
- The caller's target must share the stream protocol: `options.share_live_streams.mpeg_ts` for MPEG-TS or
  `options.share_live_streams.hls` for HLS (`source.yml`, target options).

Playback itself needs no special parameter: GET the returned `virtual_id` as usual and admission joins the running
provider stream.

`requires_free_slot` tells the client whether joining costs a connection slot:

- `false`: joining reuses the running shared stream and consumes no additional provider connection. The client may
  start playback immediately.
- `true`: the caller is at `max_connections` and has no free join left. Offer to stop another own stream with
  `DELETE /api/v1/me/streams/{uid}`, or wait.

Free shared joins: with `free_shared_joins: true`, a caller at the connection limit may still join a running shared
stream until `free_shared_joins_in_use` reaches `max_free_shared_joins`. When all paying viewers disconnect, a free join
becomes a regular connection if the caller has a spare slot; otherwise the free join ends. A recording attached to the
shared stream counts as a paying viewer.

### 4.4 Channels and EPG

#### Search channels

```bash
curl -s -G "$BASE_URL/api/v1/me/channels" \
    -H "Authorization: Bearer $TOKEN" \
    --data-urlencode "query=sports" \
    --data-urlencode "group=Sports" \
    --data-urlencode "limit=20" | jq .
```

```json
[
  {
    "virtual_id": 1042,
    "name": "Sports 1 HD",
    "group": "Sports",
    "epg_channel_id": "sports1.example.com",
    "is_group": true
  }
]
```

| Parameter | Type    | Default | Notes                                                   |
|:----------|:--------|:--------|:--------------------------------------------------------|
| `query`   | string  | none    | Case-insensitive match on name, title, group, or EPG id |
| `group`   | string  | none    | Exact group name                                        |
| `limit`   | integer | `50`    | Clamped to `1..500`                                     |

Only live channels of the caller's target are returned, after the user's content filter and cluster permissions. If the
user has no live cluster the result is `200 []`, not `403`. Failures answer `500 failed_reading_channels`.

#### EPG for one channel

```bash
curl -s -G "$BASE_URL/api/v1/me/epg" \
    -H "Authorization: Bearer $TOKEN" \
    --data-urlencode "vid=1042" \
    --data-urlencode "from=1763679600" \
    --data-urlencode "to=1763683200" | jq .
```

```json
[
  {
    "start": "2026-11-20T21:00:00+01:00",
    "start_ts": 1763679600,
    "stop": "2026-11-20T22:00:00+01:00",
    "stop_ts": 1763683200,
    "title": "Morning Match",
    "desc": "League fixture",
    "categories": ["Sports"],
    "is_live": false,
    "is_new": true
  }
]
```

`vid` is required. `from` and `to` accept Unix seconds or RFC 3339; `from` defaults to now and `to` to `from + 24h`. The
window must be non-empty and at most 48 hours. `start`/`stop` are formatted with the user's `epg_timeshift`; `start_ts`/
`stop_ts` are the unshifted Unix timestamps. A channel without an EPG id returns `200 []`.

| Status | Body                                            | Meaning                                         |
|:-------|:------------------------------------------------|:------------------------------------------------|
| `200`  | array of programme objects                      | Programmes in the window                        |
| `400`  | `invalid_from_timestamp`                        | `from` is not a timestamp or RFC 3339           |
| `400`  | `invalid_to_timestamp`                          | `to` is not a timestamp or RFC 3339             |
| `400`  | `to_must_be_after_from`                         | Empty or reversed window                        |
| `400`  | `window_exceeds_48_hours`                       | Window is longer than 48 hours                  |
| `404`  | `channel_not_found`                             | Channel is absent, filtered, or no live cluster |
| `500`  | `failed_reading_channel` / `failed_reading_epg` | Server-side read failure                        |

#### Web player live groups

Requires `player_features.web_player: true`; otherwise returns `403 {"error":"feature_disabled"}`. Returns visible live
groups of the caller's target in playlist order with visible channel counts; groups with zero visible channels are omitted.
Callers without live cluster access receive `200 []`.

```bash
curl -s "$BASE_URL/api/v1/me/live/groups" \
    -H "Authorization: Bearer $TOKEN" | jq .
```

```json
[
  {
    "name": "Sports",
    "channel_count": 12
  }
]
```

#### Web player live channels

Requires `player_features.web_player: true`. Returns paged visible live channels of `group` in playlist order,
or of all groups in playlist order when `group` is missing. Logo URLs are rewritten to
`{web_ui_path}/api/v1/playlist/resource/{sealed}` so playlist users can load them without exposing upstream URLs.
`next_offset` is `null` at the end of the result.

```bash
curl -s -G "$BASE_URL/api/v1/me/live/channels" \
    -H "Authorization: Bearer $TOKEN" \
    --data-urlencode "group=Sports" \
    --data-urlencode "offset=0" \
    --data-urlencode "limit=100" | jq .
```

```json
{
  "items": [
    {
      "virtual_id": 1042,
      "name": "Sports 1 HD",
      "channel_no": 10,
      "logo": "/api/v1/playlist/resource/...",
      "group": "Sports",
      "epg_channel_id": "sports1.example.com",
      "has_catchup": true,
      "catchup_days": 3
    }
  ],
  "next_offset": null
}
```

`catchup_days` says how many days the archive of a channel goes back. It is missing when the source does not say.

| Parameter | Type    | Default | Notes                                       |
|:----------|:--------|:--------|:--------------------------------------------|
| `group`   | string  | none    | Exact group name; missing lists all groups  |
| `search`  | string  | none    | Case-insensitive text in the channel name   |
| `offset`  | integer | `0`     | Zero-based item offset                      |
| `limit`   | integer | `100`   | Positive integer, clamped to `1..500`       |

#### Web player live guide

Requires `player_features.web_player: true`. Returns the same visible channels of `group` in the same playlist order
(or of all groups when `group` is missing, or of the one channel given by `channel`), each with programmes overlapping
`[from, to)`. `start` and `stop` apply the user's `epg_timeshift`; channels without a guide return an empty
`programmes` list. With `channel`, a programme also carries its `description` when the guide has one.

```bash
curl -s -G "$BASE_URL/api/v1/me/live/guide" \
    -H "Authorization: Bearer $TOKEN" \
    --data-urlencode "group=Sports" \
    --data-urlencode "from=1763679600" \
    --data-urlencode "to=1763730000" \
    --data-urlencode "offset=0" \
    --data-urlencode "limit=50" | jq .
```

```json
{
  "items": [
    {
      "virtual_id": 1042,
      "name": "Sports 1 HD",
      "channel_no": 10,
      "logo": "/api/v1/playlist/resource/...",
      "group": "Sports",
      "epg_channel_id": "sports1.example.com",
      "has_catchup": true,
      "catchup_days": 3,
      "programmes": [
        {
          "start": "2026-11-20T21:00:00+01:00",
          "start_ts": 1763679600,
          "stop": "2026-11-20T22:00:00+01:00",
          "stop_ts": 1763683200,
          "title": "Morning Match",
          "description": "The match of the day."
        }
      ]
    }
  ],
  "next_offset": null
}
```

| Parameter | Type    | Default      | Notes                                                   |
|:----------|:--------|:-------------|:--------------------------------------------------------|
| `group`   | string  | none         | Exact group name; missing lists all groups              |
| `search`  | string  | none         | Case-insensitive text in the channel name               |
| `channel` | integer | none         | Virtual id of one channel; combines with the above      |
| `from`    | integer | `now - 2h`   | Window start in Unix timestamp seconds                  |
| `to`      | integer | `from + 14h` | Window end in Unix seconds (`to > from`, max 48h span)  |
| `offset`  | integer | `0`          | Zero-based item offset                                  |
| `limit`   | integer | `50`         | Positive integer, clamped to `1..200`                   |

Error responses on `/api/v1/me/live/*` return JSON `{"error":"<code>"}`: `403 feature_disabled`, `400 invalid_group`,
`400 invalid_offset`, `400 invalid_limit`, `400 invalid_channel`, `400 invalid_from`, `400 invalid_to`,
`400 to_must_be_after_from`,
`400 window_exceeds_48_hours`, `500 failed_reading_channels`, `500 failed_reading_epg`. Hidden groups and missing live
cluster access answer `200` with empty results so hidden items cannot be inferred.

#### Web player sessions

The web player plays a title through a session. The server picks a way the browser can play,
and the session takes one of the places of `web_player.max_streams` until it ends. These routes need
`player_features.web_player: true`.

##### `POST /api/v1/me/player/sessions`

```json
{
  "virtual_id": 1234,
  "client": {
    "hls": true,
    "containers": ["mp4", "webm"],
    "video": ["h264", "hevc"],
    "audio": ["aac", "ac3"]
  },
  "replaces": "id-of-the-session-before",
  "failed_sources": [2001],
  "avoid_sources": [2002]
}
```

Instead of `virtual_id`, a request can name one of these:

- `"recording_id": "..."`: a finished recording.
- `"archive": {"virtual_id": 1042, "start_ts": 1763679600, "duration_secs": 3600}`: a part of the archive of a channel
  with `has_catchup`. The stream begins with the full minute of `start_ts`, may last up to 24 hours and has no known
  length. To jump, start a new session with another `start_ts` and `replaces`. The user's target needs an Xtream output.

`client` says what the browser can play, codecs carry their ffprobe names. `start_secs` is optional and names the second
a film or an episode shall begin with. It only counts when the answer has a `part`. `replaces` is optional: that session ends and
the new one takes over its place. Send it when the user switches titles. `failed_sources` is optional and lists up to 64
values of `source` from earlier answers that the browser could not play (more entries are rejected as an invalid request
body). `avoid_sources` is optional with the same limit and names members this browser could not decode in an earlier
session, although the server expected them to play. Unlike `failed_sources` it does not end the search for the next
member: the start is still a new start, it may join the shared stream of the group when the member that plays there is
not avoided, and the server plans again without the avoided members when no other member is left.

A live channel can be a failover group. While the browser can play every member of the group in the same way (`mode`,
and whether the server cuts the stream), the group plays as such and keeps its shared stream and its order by quality.
Otherwise the server picks the member that plays already, when the browser can play it, or else the first one it can
play. When the picture fails although the server expected it to play, add the `source` of the answer to `failed_sources`
and start again with `replaces`: the server then goes through the members in order and skips the ones in the list. If no
member is left, the answer is the refusal of the first member that was checked, or `source_failed`. The `title` stays
the name of the group.

The server also remembers, for seven days per channel, the codecs it saw while cutting a live transport stream for
the web player. For a member of a group the newer of the probed codecs and the remembered ones counts: a member
whose picture the browser cannot play is then skipped at the next start, without anything in `failed_sources` or
`avoid_sources`. The sound of a transport stream is judged while the stream runs and converted if needed, so a
remembered sound alone excludes no member. A member asked for by its own id and a channel without a group ignore
the remembered codecs and are always tried, which refreshes them. If every member is left out only because of the
remembered codecs or `avoid_sources` and the request names no `failed_sources`, the server plans again without
them, as a first start would; with `failed_sources` the refusal stands.

The id of a member can be played directly, for example after the user picked it from `sources`. It is only replaced by
another member once it is in `failed_sources`. When the shared stream of the group plays a different member at that
moment, the picked one opens a connection of its own. With the HLS cache on, `failover-switch`
refuses to move a session (`409`) while other viewers watch the same stream, or while the session has a source of its
own next to the running stream of the group. Start a new one instead.

```json
{
  "session_id": "5f0c...",
  "mode": "hls",
  "url": "/api/v1/player/stream/5f0c.../1234.m3u8",
  "title": "Movie 1",
  "is_live": false,
  "heartbeat_secs": 20,
  "part": {"offset_secs": 600, "duration_secs": 5400}
}
```

`part` is only there for a film or an episode the server puts into another container, such as an MKV. Second 0 of the stream is
second `offset_secs` of the film, which lasts `duration_secs`. That field is missing when nobody knows the length. The
stream begins with the picture group around that second. It cannot be searched beyond what has been loaded: to jump,
start a new session with another `start_secs` and `replaces`.

`source` (integer, only for a failover group or one of its members) says what plays: the id of the group or of a member.
`sources` (array, omitted when empty) lists the members of the group in the shape of `members` in
`GET /api/v1/me/channels/{vid}/failover-members`. It needs the right `player_features.source_switch` and a group with more
than one member. `current` marks the member that plays; no member is marked while the group has not picked one yet.
`fixed_source` (boolean, omitted when false) is only there when the session plays one member of a group with more than
one member, because the request asked for it or the server picked it. That member plays or nothing: when it cannot be
opened or fails while running, add its `source` to `failed_sources` and start again, like for a format the browser
cannot play. A session of the group itself keeps the server failover and does not try the members one by one.

`mode` is `hls` or `direct` (one file with range requests). `url` is a path on this server. It works without the sign-in
token, because a video element cannot send one, so treat the session id like a password.

| Status | `error`                                                              | Meaning                                         |
|:-------|:---------------------------------------------------------------------|:------------------------------------------------|
| `403`  | `feature_disabled`                                                   | The user may not use the web player             |
| `404`  | `not_found`                                                          | Unknown title or hidden for this user           |
| `422`  | `unsupported_container`, `unsupported_video` or `unsupported_audio`  | The browser cannot play the title               |
| `502`  | `source_failed`                                                      | The source delivered no stream in time          |
| `503`  | `places_taken`                                                       | All places are in use, `Retry-After` is set     |

A live channel whose source delivers a plain transport stream is cut into HLS segments on the server. The picture is
never converted. Sound that the browser cannot play becomes AAC with ffmpeg, up to `web_player.max_conversions` streams
at a time. For such a channel the first request of the playlist waits until a segment is there, up to 45 seconds. When the channel
cannot be played after all, the playlist request answers with the errors of this table.

A film or an episode the browser cannot open, or whose sound it cannot play, goes through ffmpeg and counts as one of
`web_player.max_conversions` as long as it plays. Its picture has to be H.264 or HEVC and is never converted.
The answer to the start may take up to 10 seconds, until ffmpeg knows the length. When ffmpeg or the source fails, or no
conversion is free, the playlist request answers with the errors of this table.

##### `POST /api/v1/me/player/sessions/{id}/heartbeat`

Send it every `heartbeat_secs` while the title is open. A session without heartbeats ends on its own. `404` means that
the session has ended.

##### `DELETE /api/v1/me/player/sessions/{id}`

Ends the session and its streams and gives the place back.

#### Playing an entry as an administrator

The streams view and the playlist explorer of the administrator Web UI offer a Play button on entries that can be
played. It opens the entry in a dialog and asks for nothing from the provider before the button is pressed.

The dialog uses the same sessions as the web player, under `/api/v1/playlist/player/sessions`. These routes take the
sign-in token of the Web UI and demand the playlist read permission instead of a user of the target:

| Request                                                | Purpose                                                           |
|--------------------------------------------------------|-------------------------------------------------------------------|
| `POST /api/v1/playlist/player/sessions`                | Starts, with the body described above and a `target_id` beside it |
| `POST /api/v1/playlist/player/sessions/{id}/heartbeat` | Keeps the session, `404` when it is gone                          |
| `DELETE /api/v1/playlist/player/sessions/{id}`         | Ends the session and its streams                                  |

The title is a `virtual_id` or an `archive` of the target, a `recording_id` answers `404`. Filters and limits of users
do not apply. The session counts towards `web_player.max_streams`. Series containers and DASH entries are not offered.
Closing the dialog, leaving the page or picking another entry ends the playback at once.

#### Web player shelf (favourites and continue watching)

Requires `player_features.web_player: true`; otherwise returns `403 {"error":"feature_disabled"}`.

`GET /api/v1/me/shelf/favourites` lists paged visible favourites of the caller, newest `added_at` first. Entries whose
target item is removed or hidden from the caller stay stored and are omitted from visible results without affecting
paging offsets or exposing gaps.

| Parameter | Type    | Default | Notes                                                  |
|:----------|:--------|:--------|:-------------------------------------------------------|
| `kind`    | string  | none    | Optional filter: `live`, `movie`, or `series`          |
| `offset`  | integer | `0`     | Zero-based visible item offset                         |
| `limit`   | integer | `100`   | Positive integer, clamped to `1..500`                  |

`PUT /api/v1/me/shelf/favourites/{kind}/{virtual_id}` adds a visible item (`204 No Content`, idempotent keeping the
original `added_at`). Returns `404 {"error":"not_found"}` when missing or hidden from the caller, and
`409 {"error":"too_many_favourites"}` once 1000 entries are stored for the user.

`DELETE /api/v1/me/shelf/favourites/{kind}/{virtual_id}` removes an entry (`204 No Content`, also when absent or hidden).

`GET /api/v1/me/shelf/teams` lists all favourite teams of the caller, newest first, without paging (at most 100). Each
entry is `{"id": "...", "name": "...", "league": "..."}` in `PlayerTeamDto` form. The `id` is a team key as the matchday
player answer carries it: `<provider>:<sport>:<provider team id>`.

`PUT /api/v1/me/shelf/teams/{id}` adds a favourite team or updates name and league of a known id (`204 No Content`).
A known id keeps its original `added_at` and is rewritten only when name or league changed. The body is
`{"name": "...", "league": "..."}`. The `id` must be 1 to 128 characters of `A-Za-z0-9:._-`; `name` is 1 to 128 characters
and `league` 1 to 64 characters after trimming, without control characters. A value outside
these limits answers `400 {"error":"invalid_team"}`. Once 100 teams are stored for the user, a new team answers
`409 {"error":"too_many_teams"}`.

`DELETE /api/v1/me/shelf/teams/{id}` removes a favourite team (`204 No Content`, also when absent).

`GET /api/v1/me/shelf/continue?limit=N` (default `20`, clamped to `1..50`) returns what the user can go on with, newest
`updated_at` first. It needs `player_features.watch_progress: true`, otherwise it answers
`403 {"error":"feature_disabled"}`; unlike the favourites it does not need `web_player`, so an app can use it as well. It
holds titles the user may see:

- movies, episodes and recordings that were started and not watched to the end. Recordings need the right to read
  recordings and a target with Xtream output; they carry `recording_id`, their id in the recordings API;
- the next episode of a series whose last played episode was watched to the end. It has `next: true` and position `0`
  when it was not started yet. Episodes that were watched already are skipped, and a special (season 0) never follows a
  regular season. The next episode comes from stored details, the provider is not asked.

A series is listed once: with the episode played last, or with the one after it when that was watched. Episodes include `series_virtual_id` when known.

```json
{
  "items": [
    {
      "kind": "movie",
      "virtual_id": 20,
      "name": "Movie 20",
      "logo": "/api/v1/playlist/resource/...",
      "group": "Action",
      "added_at": 1763678400
    }
  ],
  "next_offset": null
}
```

```json
[
  {
    "kind": "episode",
    "virtual_id": 201,
    "name": "S01E01 - Pilot",
    "logo": "/api/v1/playlist/resource/...",
    "group": "Drama",
    "position_secs": 300,
    "duration_secs": 2400,
    "updated_at": 1763678400,
    "series_virtual_id": 200
  }
]
```

Favourites are stored per user in `{config_path}/user_settings/api_favourites/<encoded-username>.json` and removed when
the user is deleted. Favourite teams are stored per user in
`{config_path}/user_settings/api_favourite_teams/<encoded-username>.json`; they stay when the user moves to another
target and are removed when the user is deleted.

#### Movie and series catalog

The catalog routes answer from the stored playlist of the caller's target. Only a detail route with `load=true`
contacts the provider (see below); every other request is answered from stored data only. They require the
`player_features.web_player` right. Only titles pass that the caller's cluster rights and content filter allow, in
playlist order. A hidden title counts nowhere and answers like an absent one. Pictures are relative sealed web UI
resource addresses without user credentials, for Xtream and M3U targets alike. All routes are `GET` (and `HEAD`);
`HEAD` never loads details. A `load=true` request stores the fetched details like the Xtream info actions do, so
later requests answer from storage.

```bash
curl -s "$BASE_URL/api/v1/me/catalog/movies/groups" -H "Authorization: Bearer $TOKEN" | jq .
curl -s -G "$BASE_URL/api/v1/me/catalog/movies" \
    -H "Authorization: Bearer $TOKEN" \
    --data-urlencode "group=Movies" \
    --data-urlencode "search=space" \
    --data-urlencode "offset=0" \
    --data-urlencode "limit=60" | jq .
curl -s "$BASE_URL/api/v1/me/catalog/series/301" -H "Authorization: Bearer $TOKEN" | jq .
curl -s "$BASE_URL/api/v1/me/catalog/series/301?load=true" -H "Authorization: Bearer $TOKEN" | jq .
curl -s "$BASE_URL/api/v1/me/catalog/movies/201/related" -H "Authorization: Bearer $TOKEN" | jq .
```

```json
[
  { "group": "Movies", "count": 2 }
]
```

```json
{
  "items": [
    {
      "virtual_id": 201,
      "title": "Space Movie",
      "group": "Movies",
      "poster": "/api/v1/playlist/resource/<sealed-token>",
      "rating": 8.5,
      "year": 2024,
      "added": "1700000000"
    }
  ],
  "next_offset": null
}
```

The group routes answer the visible groups in playlist order with the number of visible titles; empty groups are
omitted. The list routes accept these parameters:

| Parameter | Type    | Default | Notes                                                              |
|:----------|:--------|:--------|:-------------------------------------------------------------------|
| `group`   | string  | none    | Exact group name; a blank value behaves like none                  |
| `search`  | string  | none    | Text or number to compare with `field`; case does not matter       |
| `field`   | string  | `any`   | What `search` is compared with, see below                          |
| `regex`   | boolean | `false` | `search` is a regular expression; ignored for rating and year      |
| `sort`    | string  | none    | `title`, `rating`, `year` or `added`; without it playlist order    |
| `order`   | string  | `asc`   | `asc` or `desc`; ignored without `sort`                            |
| `offset`  | integer | `0`     | Number of matching titles to skip                                  |
| `limit`   | integer | `60`    | Page size, clamped to `1..200`                                     |

`field` accepts these values:

| Value                                  | A title matches when                                               |
|:---------------------------------------|:-------------------------------------------------------------------|
| `any`                                  | its name, title or group contains the text                         |
| `title`                                | its name or title contains the text                                |
| `rating_gt`, `rating_eq`, `rating_lt`  | its rating is above, equal to or below the number                  |
| `year_gt`, `year_eq`, `year_lt`        | its year is after, equal to or before the number                   |

Ratings are compared with one digit after the point. A whole number with `rating_eq` stands for the whole step: `7`
matches 7.0 to 7.9, `7.3` only 7.3. Titles without a rating or year never match such a search. When the
stored details name no year, search and order use a year in brackets in the title, for example `Orbit Nine (2005)`; the
`year` of the answer stays empty then. A sorted list puts
titles without the value last in both directions, and titles with the same value stay in playlist order. A number that
cannot be read or a wrong regular expression answers `400` with `invalid_search`.

`search` works with or without `group`; both filters combine. A list answer carries the matching
titles in playlist order, or in the order of `sort`, as `items` and the `offset` of the next page as `next_offset`, which is `null`
when the page reaches the end. `rating` is the stored rating on a ten-point scale and
`added` is the stored value as published by the Xtream listing, for a series the time of its last change; fields
without a stored value are omitted.

The newest routes (`/api/v1/me/catalog/movies/newest` and `/api/v1/me/catalog/series/newest`) answer a plain array
of visible titles ordered by the stored `added` value, highest first; equal values keep the higher `virtual_id`
first. Titles without a readable `added` number are omitted. They accept one parameter: `limit` (default `20`,
clamped to `1..50`). Like the other catalog routes they answer from stored data only and never contact the provider.

The related routes (`/api/v1/me/catalog/movies/{virtual_id}/related` and `/api/v1/me/catalog/series/{virtual_id}/related`)
answer a plain array of at most `20` visible titles of the same kind that share a genre with the named title, in the
same item shape as the newest routes. The genres come from the stored details (`genre` text such as `Drama, Thriller`),
split at `,`, `/`, `|`, `;` and `&`, trimmed and compared without case. Titles are ordered by the number of shared
genres, then by the higher rating, then in playlist order; the named title itself is left out. Many providers name no
genre in their lists. When the named title or the other one has no stored genre, being in the same group is enough;
such titles come last. Like the other catalog routes they answer from stored data only and never contact the
provider. An unknown or hidden title answers `404` like the detail routes.

The detail routes answer the stored details of one visible title. Fields that are not stored are omitted:

```json
{
  "virtual_id": 201,
  "title": "Space Movie",
  "year": 2024,
  "duration": "01:30:00",
  "genre": "Drama",
  "rating": 8.5,
  "plot": "A plot",
  "director": "A Director",
  "cast": "Actor One",
  "poster": "/api/v1/playlist/resource/<sealed-token>",
  "backdrops": ["/api/v1/playlist/resource/<sealed-token>"],
  "container_extension": "mkv",
  "video_codec": "h264",
  "audio_codec": "aac"
}
```

`video_codec` and `audio_codec` are the codec names of the stored video and audio information. A series answer carries
the same fields plus `episodes_loaded` and `seasons`. Each season holds its episodes in stored order; an episode
carries `virtual_id`, `season`, `episode`, `title`, and the stored `plot`, `duration`, `still`, and
`container_extension` when present. When the episodes of a series are not stored yet, the answer carries
`episodes_loaded: false` and an empty `seasons` list.

The detail routes accept `load=true` (default false; any other value is a parameter error). Without it, or on
`HEAD`, no provider is contacted. With `load=true`, a title whose details are not stored yet (for a series: whose
episodes are not stored) is fetched once from the provider through the same path as the Xtream `get_vod_info` and
`get_series_info` actions, stored like those actions store it, and answered from storage; episode `virtual_id`
values are the playable ids of the caller's target. When the details are already stored, `load=true` contacts
nobody. If the provider answer fails, the route still answers `200` with the stored part (for a series with
`episodes_loaded: false`). Visibility (web player right, cluster rights, content filter) is checked before the
provider is asked; a hidden title answers `404` as usual and no provider request is made.

| Status | Body                         | Meaning                                                      |
|:-------|:-----------------------------|:-------------------------------------------------------------|
| `200`  | groups, page, or details     | Visible catalog data                                         |
| `400`  | `invalid_virtual_id`         | The detail id is `0`                                         |
| `400`  | `invalid_search`             | The number or regular expression in `search` cannot be read  |
| `400`  | framework rejection          | A parameter has a wrong type or an unknown value             |
| `403`  | `{"error":"forbidden"}`      | The `web_player` right is missing                            |
| `404`  | `{"error":"not_found"}`      | The title is absent, filtered, or its cluster is not allowed |
| `500`  | `failed_reading_catalog`     | The stored target playlist could not be read                 |

Errors answer as JSON `{"error":"<code>"}`. Without the movie or series cluster, the group and list routes answer
empty (`200`) and the detail routes answer `404`.

#### Unified search

`GET /api/v1/me/search` answers one search over everything the caller may see in the target playlist: live
channels, movies, and series. It requires the `web_player` right and answers from stored data only. The query
parameter `q` is required and needs at least two characters after trimming; shorter values answer `400` with
`{"error":"invalid_query"}`. The optional `limit` (default `20`, clamped to `1..50`) caps each kind separately.
Matching is a case-insensitive substring search on the name and title of each item, in playlist order; a scan
stops as soon as its kind is full. A kind whose cluster the caller may not see is not read and answers an empty
array. Live pictures are relative sealed web UI resource addresses without user credentials, like catalog posters.

```bash
curl -s -G "$BASE_URL/api/v1/me/search" \
    -H "Authorization: Bearer $TOKEN" \
    --data-urlencode "q=alpha" \
    --data-urlencode "limit=20" | jq .
```

```json
{
  "live": [
    {
      "virtual_id": 104,
      "name": "Alpha Two",
      "channel_no": 11,
      "logo": "/api/v1/playlist/resource/<sealed-token>",
      "group": "News",
      "epg_channel_id": "104.example.com",
      "has_catchup": true
    }
  ],
  "movies": [
    {
      "virtual_id": 201,
      "title": "Alpha Movie",
      "group": "Movies",
      "poster": "/api/v1/playlist/resource/<sealed-token>",
      "rating": 8.5,
      "year": 2024,
      "added": "1700000000"
    }
  ],
  "series": []
}
```

A live item carries `virtual_id`, `name`, `channel_no`, `group`, and `has_catchup`, plus `logo` and
`epg_channel_id` when stored. Errors answer as JSON `{"error":"<code>"}`: `400` with `invalid_query` for a
short query, `403` with `forbidden` without the `web_player` right, and `500` with `failed_reading_search`
when the stored playlist cannot be read.

### 4.5 Bouquet and categories

These routes are mounted at `{web_ui_path}/api/v1/user` and require Web UI access (`ui_enabled: true` and `user_ui_enabled: true`). They are the
player-facing bouquet API. The administrator target-bouquet routes under `/api/v1/target-bouquets/*` require
`playlist.read`/`playlist.write`, which a playlist user never has, so they answer `403` for player tokens.

#### List available categories

```bash
curl -s "$BASE_URL/api/v1/user/playlist/categories" -H "Authorization: Bearer $TOKEN" | jq .
```

```json
{
  "xtream": {
    "live": ["Sports", "News"],
    "vod": ["Movies"],
    "series": ["Drama"]
  },
  "m3u": {
    "live": ["Sports", "News"],
    "vod": [],
    "series": []
  }
}
```

Clusters the user may not see are empty arrays. A target without Xtream output returns empty Xtream arrays; a target
without M3U output returns empty M3U arrays. When the user exists but the target playlist is not loaded yet, the route
returns `200` with the same empty structure. `403` means the user or target cannot be resolved, or the user is denied.

#### Read and write the bouquet

```bash
curl -s "$BASE_URL/api/v1/user/playlist/bouquet" -H "Authorization: Bearer $TOKEN" | jq .
```

```json
{
  "xtream": {
    "live": ["Sports"],
    "vod": null,
    "series": null
  },
  "m3u": null,
  "xtream_mode": "whitelist",
  "m3u_mode": "whitelist",
  "xtream_order": {
    "live": { "mode": "custom", "names": ["Sports", "News"] },
    "vod": { "mode": "asc" }
  },
  "m3u_order": {
    "live": { "mode": "asc" }
  }
}
```

```bash
curl -s -X POST "$BASE_URL/api/v1/user/playlist/bouquet" \
    -H "Authorization: Bearer $TOKEN" \
    -H "Content-Type: application/json" \
    -d '{"xtream":{"live":["Sports"]},"m3u":null,"xtream_mode":"whitelist"}'
```

The request body accepts optional `xtream` and `m3u` objects, each with optional `live`, `vod`, and `series`
string arrays, and `xtream_mode` / `m3u_mode` (`whitelist`, the default, or `blacklist`). In whitelist mode an
omitted, `null`, or empty cluster list leaves that cluster unrestricted, also when another cluster has a selection.
In blacklist mode the listed groups are hidden and every other group, also one the target publishes later, is shown.
For `m3u` only `live` is used: it holds the groups of all item types.

`xtream_order` sets the order of the Xtream category lists per cluster: `{"mode":"asc"}` (A-Z),
`{"mode":"desc"}` (Z-A), or `{"mode":"custom","names":[...]}` (listed categories first, other categories after them
in provider order). `m3u_order` has the same shape and sorts the user's M3U playlist by group. Only its `live` entry is
used, for the groups of all item types. A missing cluster keeps the provider order. On POST an omitted `xtream_order` or `m3u_order` keeps the
stored order and `{}` removes it. Only clients that order by `get_live_categories`, `get_vod_categories`, and
`get_series_categories` follow `xtream_order`; the M3U text playlist follows `m3u_order`, while the HDHomeRun
lineup and stream lists keep the provider order.

The route answers `200` on success, `403` when the user or target is not resolvable or the user is denied, and `500`
when the bouquet cannot be written. A GET answers `500` when a stored bouquet or order file cannot be read. A GET that cannot resolve the user
answers `200 {}`; do not treat that as an empty but valid bouquet.

Bouquets only personalize category listings. They are **not** an access-control boundary: a direct stream URL outside
the bouquet still works if the content filter allows it.

### 4.6 Recordings

Recordings are commands. There is no route that lists tasks or reports the quota over REST. Every successful command
answers `204 No Content`; the authoritative state arrives on the WebSocket snapshot (section 4.7) or through the MCP
tool `me_list_recordings`.

The recording commands, rules, health, and media routes are wrapped by the global DVR gate: the `video.recording`
block must exist and `video.recording.enabled` must be `true`. With the DVR switched off, they answer `501` with
`{"error":"recording_disabled"}`. `GET /api/v1/recording/availability` is the preflight: `204` when the DVR is
usable for the caller, `403 recording_forbidden` when the caller has no recording permission, `501 recording_disabled`
when it is switched off. Recurring weekly rules share these gates and are documented in section 4.10.

#### Levels

| `player_features.recording` | Permissions granted                                                          | Capabilities                         |
|:----------------------------|:-----------------------------------------------------------------------------|:-------------------------------------|
| `none`                      | none                                                                         | No DVR access                        |
| `read`                      | `recording.read`                                                             | Play, download, snapshot             |
| `private`                   | `recording.read`, `recording.create`, `recording.manage`, `recording.delete` | Also create and manage private items |
| `shared`                    | the `private` set plus `recording.share`                                     | Also create shared recordings        |

Each level includes the previous one. `none` makes `/me/capabilities` report `recording: "none"` and
`effective_permissions: []`, and the WebSocket answers with error code `recording_forbidden`
(`{"RecordingWsError": {"code": "recording_forbidden"}}`).

`player_features.private_recordings` (default `true`) controls private creation separately: when `false`, creating
private recordings (live or VOD/media) and any rule create or edit that leaves an enabled private recurring rule are
denied (`403`, rule error code `recording_rule_private_not_allowed`), even at level `private` or `shared` (so `recording: shared`
with `private_recordings: false` allows shared creation only). Existing private recordings stay readable, cancellable,
and deletable by their owner; existing private rules can be disabled, switched to shared, or deleted.

#### Quota and concurrency

Two independent limits apply when a recording is admitted:

- **Quota.** Private recordings are charged to the owner's private pool. The limit is resolved in this order:
  `video.recording.quota.per_user["api:<user>"]`, then `player_features.recording_quota`, then
  `video.recording.quota.default_private`. No value means unlimited. Shared recordings are charged to the shared
  pool (`video.recording.quota.shared`). Over-quota creates answer `400 recording_quota_exceeded`.
- **Concurrency.** `player_features.max_concurrent_recordings` limits overlapping active recordings in the padded
  window. Entries that attach to an existing materialization do not consume a slot. Over-limit creates answer
  `400 recording_concurrency_exceeded`.

A create that does not fit on disk answers `507` with `recording_disk_full`.

#### Create a recording

The source is named by server-owned identifiers; a stream URL is never accepted.
For a player token, `source.target_id` may be omitted and defaults to the caller's own target.

```bash
curl -s -X POST "$BASE_URL/api/v1/recording/requests" \
    -H "Authorization: Bearer $TOKEN" \
    -H "Content-Type: application/json" \
    -H "Idempotency-Key: 5f1c0f1e-2b7a-4f5d-9d2e-6c3f0f1b2a44" \
    -d '{
          "source": {
            "target_id": "main",
            "virtual_id": "1042",
            "cluster": "Live",
            "input_name": ""
          },
          "program_title": "Morning Match",
          "program_start": 1763679600,
          "program_end": 1763683200,
          "pre_roll_secs": 30,
          "post_roll_secs": 60,
          "visibility": "private"
        }'
```

| Field            | Type   | Required | Notes                                                                     |
|:-----------------|:-------|:---------|:--------------------------------------------------------------------------|
| `source`         | object | yes      | `target_id` (target name), `virtual_id` (string), `cluster`, `input_name` |
| `program_title`  | string | yes      | Display title                                                             |
| `program_start`  | int    | live     | Programme start, Unix seconds                                             |
| `program_end`    | int    | live     | Programme end, Unix seconds                                               |
| `pre_roll_secs`  | int    | no       | Padding before the programme                                              |
| `post_roll_secs` | int    | no       | Padding after the programme                                               |
| `visibility`     | enum   | yes      | `private` or `shared`                                                     |
| `channel_id`     | string | no       | EPG channel id, for rows without a playlist id                            |
| `channel_name`   | string | no       | Display title that picks among streams sharing one EPG id                 |
| `epg`            | object | no       | Optional EPG episode metadata, passed through to the metadata record      |

`source.cluster` is `Live`, `Video`, or `Series`. `source.input_name` may be empty; the server then resolves the input
from the playlist item. For a `Live` source the programme window is mandatory. For `Video` and `Series` the programme
fields, pre-roll, and post-roll must be absent; the recording is a resumable transfer of the whole item.

The response is `204 No Content`. The new id is **not** in the response; read it from the next snapshot.

Idempotency: the optional `Idempotency-Key` header is scoped to the principal. The same key with the same body returns
the original `204` without creating a second recording. The same key with a different body answers
`409 recording_idempotency_conflict`. The record survives a restart and is kept for 24 hours.

Status codes:

| Status | Body code                                                                            | Meaning                                           |
|:-------|:-------------------------------------------------------------------------------------|:--------------------------------------------------|
| `204`  | ---                                                                                  | Accepted (or idempotent replay)                   |
| `400`  | `recording_invalid_source`                                                           | Source does not resolve in the caller's target    |
| `400`  | `recording_invalid_interval`                                                         | Window is empty or reversed                       |
| `400`  | `recording_padding_limit_exceeded`                                                   | Padding exceeds the configured maximum            |
| `400`  | `recording_duplicate`                                                                | Same principal, target, and window already exist  |
| `400`  | `recording_quota_exceeded`                                                           | Quota would be exceeded                           |
| `400`  | `recording_concurrency_exceeded`                                                     | Concurrent recording limit would be exceeded      |
| `400`  | `recording_invalid_state`                                                            | Task is not in a state that accepts the operation |
| `400`  | `recording_invalid_path`                                                             | Path policy violation                             |
| `403`  | `recording_forbidden`                                                                | Missing permission                                |
| `403`  | `recording_shared_not_administrator`                                                 | Shared visibility without `recording.share`       |
| `409`  | `recording_idempotency_conflict`                                                     | Same key, different body                          |
| `422`  | `recording_invalid_interval` / `recording_invalid_source` / `recording_invalid_path` | Live fields missing or on the wrong cluster       |
| `501`  | `recording_disabled`                                                                 | DVR is switched off                               |
| `507`  | `recording_disk_full`                                                                | Not enough free disk space                        |
| `500`  | `recording_persistence_failed` / `recording_io_error`                                | Server-side failure                               |

Error bodies are JSON: `{"error":"<code>"}`.

#### Edit, cancel, delete

```bash
curl -s -X PATCH "$BASE_URL/api/v1/recording/requests/3f6a1e0c-7d3a-4b5e-9c1e-0a2b6c8d9e10" \
    -H "Authorization: Bearer $TOKEN" \
    -H "Content-Type: application/json" \
    -d '{"program_start":1763679900,"program_end":1763683500,"pre_roll_secs":15}'

curl -s -X POST \
    "$BASE_URL/api/v1/recording/requests/3f6a1e0c-7d3a-4b5e-9c1e-0a2b6c8d9e10/cancel" \
    -H "Authorization: Bearer $TOKEN"

curl -s -X DELETE \
    "$BASE_URL/api/v1/recording/requests/3f6a1e0c-7d3a-4b5e-9c1e-0a2b6c8d9e10" \
    -H "Authorization: Bearer $TOKEN"
```

The edit body accepts optional `program_start`, `program_end`, `pre_roll_secs`,
`post_roll_secs`, `program_title`, `channel_id`, and `channel_name`. All three commands answer `204` and return
`404 recording_unknown` for an unknown id, `403 recording_forbidden` for a foreign entry, and
`400 recording_invalid_state` when the task state does not allow the command.

The materialization routes (`/api/v1/recording/materializations/{id}/pause|resume|retry|restart` and
`DELETE /api/v1/recording/materializations/{id}`) and `/api/v1/recording/health` are administrator-only. A playlist
user gets `403 recording_forbidden` from them and cannot address them from a snapshot. The recurring rule routes
(`/api/v1/recording/rules`) are the exception: playlist users reach them as documented in section 4.10.

#### Conflict preview

For a player token, `source.target_name` may be omitted and defaults to the caller's own target.

```bash
curl -s -X POST "$BASE_URL/api/v1/recording/conflicts/preview" \
    -H "Authorization: Bearer $TOKEN" \
    -H "Content-Type: application/json" \
    -d '{
          "source": {"target_name":"main","virtual_id":"1042","input_name":""},
          "candidate": {"padded_start":1763679570,"padded_end":1763683260,
                        "pre_roll_secs":30,"post_roll_secs":60,"priority":0}
        }'
```

```json
{
  "severity": "possible_capacity_wait",
  "provider_scope": "provider_a",
  "overlap_segments": [{"start": 1763679600, "end": 1763683200, "peak_demand": 3}]
}
```

`severity` is `no_known_conflict`, `possible_capacity_wait`, or `likely_missed_window`. `provider_scope` and
`overlap_segments` are omitted when empty. The preview is advisory and writes nothing. The REST route checks
authentication and source visibility only; the MCP tool additionally requires `recording.create`. Errors use
`{"error":"<code>"}`, for example `400 recording_invalid_source`.

### 4.7 Recording snapshot over WebSocket

The WebSocket is `GET {BASE_URL}/ws`. It uses binary frames.

1. Open the connection.
2. Send one binary frame containing a single byte `0x04` (protocol version 4). The server echoes the same byte.
3. Send a binary frame containing the JSON text `{"Auth":"<token>"}`. The server answers the JSON text `"Authorized"`.
4. Send a binary frame containing the JSON text `"RecordingSnapshotRequest"`.
5. Read the binary frame with the snapshot.

Every frame after the version byte is UTF-8 JSON; only the version handshake is a single raw byte. Do not wrap
messages in a `type` field: send each message directly as an externally keyed JSON object or string (such as
`{"Auth": "<token>"}` or `"RecordingSnapshotRequest"`).

Exact snapshot message:

```json
{
  "RecordingSnapshotResponse": {
    "revision": 12,
    "available": true,
    "quota": {
      "private_used_bytes": 4294967296,
      "private_limit_bytes": 21474836480,
      "shared_used_bytes": 0,
      "shared_limit_bytes": null
    },
    "tasks": [
      {
        "id": "3f6a1e0c-7d3a-4b5e-9c1e-0a2b6c8d9e10",
        "title": "Morning Match",
        "kind": "live",
        "priority": "normal",
        "status": "completed",
        "retry_attempts": 0,
        "transferred_bytes": 4294967296,
        "restart_from_beginning_required": false,
        "owner_id": "api:alice",
        "visibility": "private",
        "channel_id": "sports1.example.com",
        "channel_name": "Sports 1 HD",
        "program_title": "Morning Match",
        "program_start": 1763679600,
        "program_end": 1763683200,
        "scheduled_start": 1763679570,
        "scheduled_end": 1763683260,
        "pre_roll_secs": 30,
        "post_roll_secs": 60,
        "completed_at": 1763683300,
        "filename": "Morning-Match-2026-11-20.ts",
        "allowed_actions": {
          "pause": false,
          "resume": false,
          "cancel": false,
          "retry": false,
          "edit": false,
          "remove": true
        }
      }
    ]
  }
}
```

| Field                       | Notes                                                                                                                                    |
|:----------------------------|:-----------------------------------------------------------------------------------------------------------------------------------------|
| `revision`                  | Monotonic queue revision; a gap means you missed a change                                                                                |
| `available`                 | The DVR can accept work                                                                                                                  |
| `quota.private_limit_bytes` | Resolved private limit; `null` means unlimited                                                                                           |
| `quota.shared_limit_bytes`  | Resolved shared limit; `null` means unlimited                                                                                            |
| `tasks[].id`                | Request id; use it for edit, cancel, delete, and media URLs                                                                              |
| `tasks[].kind`              | `live`, `vod`, or `series`                                                                                                               |
| `tasks[].priority`          | `high`, `normal`, or `background`                                                                                                        |
| `tasks[].status`            | `scheduled`, `queued`, `waiting_for_capacity`, `retry_waiting`, `running`, `paused`, `cancelling`, `completed`, `failed`, or `cancelled` |
| `tasks[].owner_id`          | Present only for the owner's own entries                                                                                                 |
| `tasks[].allowed_actions`   | Server-computed controls; render exactly these                                                                                           |

All other task fields are optional and omitted when absent. The snapshot is owner-filtered: a private entry of another
user never appears, and an API user sees shared entries only from its own target and inside its content filter.

Failure frames:

- `"Unauthorized"`: no token, or an invalid or expired token.
- `{"RecordingWsError":{"code":"recording_token_refresh_required"}}`: the token schema is stale; refresh the token.
- `{"RecordingWsError":{"code":"recording_disabled"}}`: the DVR is switched off.
- `{"RecordingWsError":{"code":"recording_forbidden"}}`: the caller has no `recording.read`.

### 4.8 Recording media

The `id` is the same request id that appears in the snapshot.

```bash
# Playback; HTTP Range is supported
curl -s -D - -H "Authorization: Bearer $TOKEN" \
    -H "Range: bytes=0-1048575" \
    "$BASE_URL/api/v1/library/recording/playback/3f6a1e0c-7d3a-4b5e-9c1e-0a2b6c8d9e10" \
    --output segment.bin

# Download
curl -s -OJ -H "Authorization: Bearer $TOKEN" \
    "$BASE_URL/api/v1/library/recording/download/3f6a1e0c-7d3a-4b5e-9c1e-0a2b6c8d9e10"
```

`playback` and `download` accept a single RFC 7233 byte range (`bytes=START-END`, `bytes=START-`, `bytes=-N`). A
satisfiable range answers `206 Partial Content` with `Content-Range` and `Content-Length`. An unsatisfiable range answers
`416 Range Not Satisfiable` with `Content-Range: bytes */<total>`. Without a range the whole file is served with `200`.
Both routes set `Accept-Ranges: bytes` and `Content-Type: application/octet-stream`; `download` also sets a
`Content-Disposition: attachment` with an ASCII fallback name and a UTF-8 `filename*`.

`thumbnail` is not implemented in this build: after an access check it answers `404` with an empty body. Do not retry it
in a loop.

| Status | Body                                                               | Meaning                                                       |
|:-------|:-------------------------------------------------------------------|:--------------------------------------------------------------|
| `200`  | media                                                              | Full file                                                     |
| `206`  | media                                                              | Requested range                                               |
| `401`  | `invalid token`                                                    | Missing or invalid token; `X-Token-Refresh` when schema stale |
| `403`  | `{"error":"recording_missing_permission"}` / `recording_forbidden` | Not allowed for this recording                                |
| `404`  | `{"error":"recording_not_found"}`                                  | Unknown id, or the file is gone                               |
| `409`  | `{"error":"recording_in_deleting_state"}`                          | The recording is being deleted                                |
| `416`  | empty                                                              | Unsatisfiable `Range`                                         |
| `501`  | `{"error":"recording_disabled"}`                                   | DVR is switched off                                           |

### 4.9 MCP player tools

The MCP endpoint is `POST {BASE_URL}/mcp`, stateless JSON-RPC 2.0 over `application/json`. It is mounted only when
`mcp.enabled: true`. Supported protocol versions: `2025-06-18`, `2025-03-26`, `2024-11-05`.

Authentication is the same Bearer token. A missing or invalid token is a transport-level `401`. An `Origin` header, when
present, must match the request `Host` or an entry in `mcp.allowed_origins`; otherwise the answer is `403`.

Tools follow `mcp.player_tools` and the caller's features:

- `off`: no player tools.
- `read`: read-only player tools whose feature is effective.
- `write`: read and write player tools whose feature is effective.

When Web UI authentication is disabled, the endpoint is forced read-only and no player tools are offered.

Administrator tools are never listed for an API user, and calling one returns `-32602` with `Unknown tool: <name>`.

```json
{"jsonrpc":"2.0","id":0,"method":"initialize",
 "params":{"protocolVersion":"2025-06-18","capabilities":{},
           "clientInfo":{"name":"example-player","version":"1.0.0"}}}
```

```json
{"jsonrpc":"2.0","id":1,"method":"tools/list","params":{}}
```

```json
{
  "jsonrpc": "2.0",
  "id": 1,
  "result": {
    "tools": [
      {
        "name": "me_capabilities",
        "description": "Discovers effective capabilities and limits of the authenticated playlist user (connection limits, active connections, recording level, quota, and permitted features).",
        "inputSchema": {"type": "object", "properties": {}, "additionalProperties": false},
        "annotations": {"readOnlyHint": true, "openWorldHint": false}
      }
    ]
  }
}
```

```json
{"jsonrpc":"2.0","id":2,"method":"tools/call",
 "params":{"name":"me_search_channels","arguments":{"query":"NoSuchChannel"}}}
```

```json
{
  "jsonrpc": "2.0",
  "id": 2,
  "result": {
    "content": [
      {
        "type": "text",
        "text": "[]"
      }
    ],
    "isError": false
  }
}
```

| Tool                     | Kind  | Underlying route                          | Feature gate       | Arguments                                                                                         |
|:-------------------------|:------|:------------------------------------------|:-------------------|:--------------------------------------------------------------------------------------------------|
| `me_capabilities`        | read  | `GET /me/capabilities`                    | none               | none                                                                                              |
| `me_search_channels`     | read  | `GET /me/channels`                        | none               | optional `query`, `group`, `limit`                                                                |
| `me_get_epg`             | read  | `GET /me/epg`                             | none               | `vid`; optional `from`, `to`                                                                      |
| `me_list_streams`        | read  | `GET /me/streams`                         | none               | none                                                                                              |
| `me_stop_stream`         | write | `DELETE /me/streams/{uid}`                | none               | `uid`                                                                                             |
| `me_list_sources`        | read  | `GET /me/channels/{vid}/failover-members` | `source_switch`    | `vid`                                                                                             |
| `me_switch_source`       | write | `POST /me/streams/{uid}/failover-switch`  | `source_switch`    | `uid`, `member_vid`                                                                               |
| `me_split_stream`        | write | `POST /me/streams/{uid}/split`            | `source_switch`    | `uid`                                                                                             |
| `me_list_joinable`       | read  | `GET /me/streams/joinable`                | `joinable_streams` | none                                                                                              |
| `me_list_recordings`     | read  | recording snapshot (internal)             | `recording.read`   | none                                                                                              |
| `me_record_program`      | write | `POST /recording/requests`                | `recording.create` | `vid`, `program_start`, `program_end`, `title`; optional padding and `visibility`                 |
| `me_cancel_recording`    | write | `POST /recording/requests/{id}/cancel`    | `recording.create` | `id`                                                                                              |
| `me_delete_recording`    | write | `DELETE /recording/requests/{id}`         | `recording.create` | `id`                                                                                              |
| `me_recording_conflicts` | read  | `POST /recording/conflicts/preview`       | `recording.create` | `vid`, `program_start`, `program_end`; optional padding, `priority`                               |
| `me_list_rules`          | read  | `GET /recording/rules`                    | `recording.read`   | none                                                                                              |
| `me_create_rule`         | write | `POST /recording/rules`                   | `recording.create` | `vid`, `weekday`, `local_start_time`, `duration_secs`; optional `timezone`, `visibility`, padding |
| `me_delete_rule`         | write | `DELETE /recording/rules/{id}`            | `recording.create` | `id`; optional `future` (`retain` default)                                                        |

`me_split_stream` returns the route response with the password in the reconnect `url` replaced by `***`, so an
assistant can hand the URL to a client without the credential appearing in the transcript.

The tool `me_record_program` builds the REST body itself: it fills `source.target_id` with the caller's target name,
`source.virtual_id` with `vid`, `source.cluster` with `Live`, and `source.input_name` with an empty string. It also sends
an `Idempotency-Key` derived from the caller identity and the arguments, so repeating the same call does not create a
duplicate. `me_recording_conflicts` is a read tool by kind, but it requires the write capability because it previews a
create.

Tool failures are returned as `isError: true` with the REST status and code in the text; they are not JSON-RPC errors.
Unknown or hidden tool names, invalid arguments, and malformed requests are JSON-RPC errors (`-32602`, `-32600`,
`-32700`); an unknown method is `-32601`. Notifications (no `id`) receive `202 Accepted` with no body.

### 4.10 Recurring recording rules

Rules schedule a live recording on every matching occurrence. Unlike one-off recording requests they live on the
recording routes, not under `/me`, but an API user reaches them with the same Bearer token:

```text
GET    /api/v1/recording/rules
POST   /api/v1/recording/rules
PATCH  /api/v1/recording/rules/{id}
DELETE /api/v1/recording/rules/{id}?future=retain|cancel
```

The DVR gate applies: with `video.recording.enabled: false` every rule route answers `501 recording_disabled`.
Otherwise the recording level decides what the caller may do:

- `read`: list rules (own rules plus shared rules of the own target that pass the content filter).
- `private`: additionally create, edit, and delete own private rules.
- `shared`: additionally create, edit, and delete own shared rules.
- `none`: `403 recording_forbidden`.

Another user's private rule is invisible in the list, and every mutation of a foreign rule answers
`403 recording_rule_not_owner`. Changing the target of an existing rule is impossible; a rule keeps the source it was
created with.

#### List rules

```bash
curl -s "$BASE_URL/api/v1/recording/rules" -H "Authorization: Bearer $TOKEN" | jq .
```

Response (`200 OK`) is an array; `revision` is the queue revision observed while the list was assembled:

```json
[
  {
    "revision": 12,
    "id": "rule-1763678400-ab12cd34",
    "owner_id": "api:alice",
    "own": true,
    "visibility": "private",
    "enabled": true,
    "source": {
      "target_id": "main",
      "virtual_id": "1042",
      "is_group": false
    },
    "channel_id": "sports1.example.com",
    "body": {
      "kind": "weekly_timeslot",
      "weekday": 3,
      "local_start_time": "20:00",
      "duration_secs": 3600,
      "timezone": "Europe/Berlin"
    },
    "pre_roll_secs": 0,
    "post_roll_secs": 0,
    "created_at": 1763678400,
    "updated_at": 1763678400
  }
]
```

`own` indicates whether the rule belongs to the caller. `owner_id` is included only for the caller's own rules
(omitted for shared rules of other users). For playlist users, `source` contains `target_id`, `virtual_id`, and
`is_group`; provider internals (`input_name`, `provider_id`) are omitted. Administrators receive the full rule shape
instead, including `source.input_name` and `source.provider_id`. `channel_id` and the group flag are server-resolved
and read-only. A shared rule of the own target is listed only when the source channel passes the caller's content
filter.

#### Create a rule

```bash
curl -s -X POST "$BASE_URL/api/v1/recording/rules" \
    -H "Authorization: Bearer $TOKEN" \
    -H "Content-Type: application/json" \
    -d '{
          "virtual_id": "1042",
          "body": {
            "kind": "weekly_timeslot",
            "weekday": 3,
            "local_start_time": "20:00",
            "duration_secs": 3600,
            "timezone": "Europe/Berlin"
          },
          "pre_roll_secs": 0,
          "post_roll_secs": 60,
          "visibility": "private"
        }'
```

| Field            | Type   | Required | Notes                                                             |
|:-----------------|:-------|:---------|:------------------------------------------------------------------|
| `target_id`      | string | no       | Own target name or numeric id; defaults to the caller's target    |
| `virtual_id`     | string | yes      | Playlist id of the channel, or an EPG channel id                  |
| `input_name`     | string | no       | Playlist users: ignored (server-derived); Web UI: empty resolves  |
| `channel_id`     | string | no       | Stable EPG channel id used as matching fallback                   |
| `body`           | object | yes      | `weekly_timeslot` (below); `new_episode` is rejected              |
| `visibility`     | enum   | no       | `private` (default) or `shared`; `shared` needs `recording.share` |
| `pre_roll_secs`  | int    | no       | At most `900`                                                     |
| `post_roll_secs` | int    | no       | At most `1800`                                                    |

For playlist users the server stores `target_id` as the resolved target name and derives `source.input_name` from
the playlist; a client-supplied `input_name` is ignored, and `source.provider_id` is never exposed.

The weekly body is `{"kind":"weekly_timeslot","weekday":3,"local_start_time":"20:00","duration_secs":3600,"timezone":"Europe/Berlin"}`.
`weekday` is ISO 8601 (`1` = Monday .. `7` = Sunday), `local_start_time` is exactly `HH:MM` in 24-hour form, and
`timezone` is an IANA name. A successful create answers `200 OK` with the same rule shape as the list entry.

Rules are limited per user by `player_features.max_recording_rules` (default `10`, counting private and shared rules).
The N+1st create answers `400 recording_rule_limit_exceeded`. Only users with recording level `private` or `shared`
can create rules at all; creating or updating a `private` rule also requires `player_features.private_recordings: true`.

The scheduler re-checks the owner before each materialization: a disabled, banned, pending, or expired account, a
recording level below `private`, `private_recordings: false` on a `private` rule, or a rule whose target is no longer
the user's target produces no new recordings. The rule stays stored and resumes when the user is active again. Deleting
a playlist user removes every rule they own, together with their watch progress.

#### Edit a rule

```bash
curl -s -X PATCH "$BASE_URL/api/v1/recording/rules/rule-1763678400-ab12cd34" \
    -H "Authorization: Bearer $TOKEN" \
    -H "Content-Type: application/json" \
    -d '{"pre_roll_secs":120,"enabled":false}'
```

Editable fields: `body`, `visibility`, `enabled`, `channel_id`, `clear_channel_id`, `pre_roll_secs`, `post_roll_secs`.
The source, owner, and target are immutable. A `private`-only user cannot promote a rule to `shared`
(`403 recording_shared_not_administrator`). The answer is `200 OK` with the updated rule, in the same shape as the list
entry (redacted for playlist users, the full rule for administrators).

#### Delete a rule

```bash
curl -s -X DELETE "$BASE_URL/api/v1/recording/rules/rule-1763678400-ab12cd34?future=retain" \
    -H "Authorization: Bearer $TOKEN"
```

`future` is **required** on REST: `retain` keeps already scheduled recordings, `cancel` cancels upcoming inactive
occurrences and removes the rule. A missing parameter answers `400 recording_rule_invalid_future`. Success is
`204 No Content`. If cancelling the queue succeeds but deleting the rule fails, the answer is
`500 recording_rule_partial_operation`; re-read the rule list before retrying.

#### Rule errors

| Status | Code                                     | Meaning                                            |
|:-------|:-----------------------------------------|:---------------------------------------------------|
| `400`  | `recording_invalid_source`               | Channel is not in the own target or content filter |
| `400`  | `recording_rule_invalid`                 | Malformed rule body, source, timezone, or padding  |
| `400`  | `recording_rule_invalid_future`          | `future` missing or not `retain`/`cancel`          |
| `400`  | `recording_rule_limit_exceeded`          | `max_recording_rules` reached                      |
| `400`  | `recording_rule_new_episode_unsupported` | `new_episode` body is not implemented              |
| `403`  | `recording_forbidden`                    | Recording level `none` or no `recording.manage`    |
| `403`  | `recording_rule_not_owner`               | The rule belongs to another user                   |
| `403`  | `recording_rule_private_not_allowed`     | Enabled private rule, `private_recordings` off     |
| `403`  | `recording_shared_not_administrator`     | Shared visibility without `recording.share`        |
| `404`  | `recording_rule_unknown`                 | Rule id does not exist                             |
| `500`  | `recording_persistence_failed`           | Rule store could not be written                    |
| `501`  | `recording_disabled`                     | DVR is switched off                                |

The MCP tools `me_list_rules` (read), `me_create_rule` and `me_delete_rule` (write) call the same routes. The MCP
create tool builds the weekly body from `vid`, `weekday`, `local_start_time`, `duration_secs`, and `timezone`. The MCP
delete tool defaults `future` to `retain`, so agents do not have to pass it.

### 4.11 Watch progress

With `player_features.watch_progress: true` a user can store playback position per media item and resume later. The
gate answers `403 feature_disabled` when the feature is off.

```text
GET    /api/v1/me/progress
DELETE /api/v1/me/progress
GET    /api/v1/me/progress/{kind}/{item_id}
PUT    /api/v1/me/progress/{kind}/{item_id}
POST   /api/v1/me/progress/{kind}/{item_id}
DELETE /api/v1/me/progress/{kind}/{item_id}
```

`kind` is `movie`, `episode`, or `recording`. `item_id` is the Xtream stream id the player actually plays: the movie
id, the episode id from `get_series_info`, or the recording's persisted `vod_id`. It must be greater than `0`; `0`
answers `400 invalid_item_id`. Progress is purely personal data: ids are accepted without a visibility check and never leak
another user's library.

#### Save progress

```bash
curl -s -X PUT "$BASE_URL/api/v1/me/progress/episode/4711" \
    -H "Authorization: Bearer $TOKEN" \
    -H "Content-Type: application/json" \
    -d '{"position_secs":1500,"duration_secs":3000,"series_id":88}'
```

| Field           | Type | Required | Notes                                                     |
|:----------------|:-----|:---------|:----------------------------------------------------------|
| `position_secs` | int  | yes      | Current playback position in seconds                      |
| `duration_secs` | int  | no       | Total length; enables the automatic `watched` calculation |
| `watched`       | bool | no       | Explicit override; wins over the automatic calculation    |
| `series_id`     | int  | no       | Series id, so a client can group episodes                 |
| `age_secs`      | int  | no       | Only with `POST`: how long ago the position was reached   |

The operator can limit which titles are tracked (`web_player.progress_filter`). A report for any other title answers
`204 No Content` as well and nothing is stored. A later `GET` answers `404`, or with the position that was stored before
the filter was set. A client needs no special case for it.

Success is `204 No Content`. The request body limit is 4 KiB (`413` above it). A missing JSON content type answers `415`,
malformed JSON `400`, and a well-formed body with the wrong field types `422`. If the user was deleted while the request
was being processed, the answer is `401`. Omitted `duration_secs` and `series_id` keep the stored values; omit them to
update only the position.

**Late reports.** The last report wins. A client that could not reach the server keeps the last position of each title
and sends it later with `POST` to the same address and `age_secs`, the seconds that passed since. The server works out
the time from it, so the clock of the device does not matter.

| Answer                   | Meaning                                                                                       |
|:-------------------------|:----------------------------------------------------------------------------------------------|
| `204 No Content`         | Stored                                                                                        |
| `409 Conflict`           | A newer position is stored, for example by the living room TV. The body is that record        |
| `410 Gone`               | Too old to be kept, drop it                                                                   |
| `405 Method Not Allowed` | The server does not know late reports, drop it. Never send it with `PUT` instead              |

A `PUT` with `age_secs` answers `400 late_report_needs_post`, a `POST` without it `400 missing_age_secs`. A deleted
record leaves no trace, so a late report creates it again.

`watched` is derived when the client does not send it:

- an explicit `watched` always wins;
- an item becomes watched at 90 % of `duration_secs` (duration must be greater than `0`);
- otherwise an already watched item stays watched while `position_secs >= 60` and drops back to unwatched below 60 s.

#### Read progress

```bash
curl -s "$BASE_URL/api/v1/me/progress/episode/4711" -H "Authorization: Bearer $TOKEN" | jq .
curl -s "$BASE_URL/api/v1/me/progress?kind=episode&watched=false&limit=20" \
    -H "Authorization: Bearer $TOKEN" | jq .
```

```json
{
  "kind": "episode",
  "item_id": 4711,
  "position_secs": 1500,
  "duration_secs": 3000,
  "watched": false,
  "series_id": 88,
  "updated_at": 1763678400
}
```

The list returns an array of the same objects, newest `updated_at` first. Query parameters: `kind` (filter), `watched`
(`true`/`false` filter), and `limit` (default `50`, clamped to `1..=500`). A single unknown item answers `404` with an
empty body.

The list carries an `ETag`. Send it back in `If-None-Match`; as long as nothing changed the answer is `304 Not Modified`
without a body.

#### Delete progress

`DELETE /api/v1/me/progress/{kind}/{item_id}` removes one entry; `DELETE /api/v1/me/progress` removes all entries of
the caller. Both answer `204 No Content`, also when nothing existed.

#### Changes from other devices

Clients of the [player event stream](#412-player-event-stream) get `progress_changed` with the whole record, and
`progress_removed`, right after the change was stored. Without the event stream, read the list with `If-None-Match` when
the app starts and when it comes back to the front.

#### Storage and limits

Progress is stored per user in `{config_path}/user_settings/api/<encoded-username>.json`, written atomically under the
file lock. It is capped at 500 entries per user and 180 days of retention; the oldest entries are dropped first. The
file is removed together with the user, like the user settings; deleting a playlist user also deletes all of their
recording rules.

#### Recommended client flow: resume watching

1. On start, request `GET /api/v1/me/capabilities`; continue only when `watch_progress` is `true`. Show
   `GET /api/v1/me/shelf/continue` as the first row of the app.
2. When the user opens a movie, episode, or recording, call `GET /api/v1/me/progress/{kind}/{item_id}`; on `404` start
   at `0`.
3. Seek to `position_secs` (offer "resume" when it is below `duration_secs - 60`).
4. Send `PUT` every ~30 seconds and once when playback pauses, stops or ends, also when the app goes to the
   background. Include `duration_secs` so the server can set `watched` automatically, and `series_id` for episodes. Do
   not report before the title went on at its saved position, or the start overwrites it.
5. Keep the last position on the device when a `PUT` fails for lack of a network, and send it as a late report with
   `POST` and `age_secs` once the server answers again. On `409` take the record of the answer.
6. On `progress_changed` update the bars in the lists, but do not move a title that is playing on this device. The device
   that sent the report gets the event too. Drop an event whose `updated_at` is older than the record you have.
7. Wipe an item with `DELETE .../{kind}/{item_id}` when the user chooses "start over"; use the collection `DELETE` for
   a logout-repair action.

### 4.12 Player event stream

With `player_features.event_stream: true` a client can subscribe to a personal JSON event stream. This is a WebSocket
at `GET {BASE_URL}/api/v1/me/events`; it is **not** the binary `/ws` recording protocol.

#### Authentication

Two forms are accepted:

1. `Authorization: Bearer <token>` on the WebSocket upgrade. An invalid token answers `401` before the upgrade, a
   disabled feature or network access rule denial `403`, and a fifth concurrent socket `429` (empty body).
2. No header: the server accepts the upgrade and waits up to 5 seconds for the first **text** frame:

```json
{"type":"auth","token":"<token>"}
```

There is no token in the query string; tokens in URLs end up in access logs. On success the server sends the
`connected` event. On failure it sends an `error` frame and closes with code `1008`:

| Frame                                            | Close reason           | Meaning                               |
|:-------------------------------------------------|:-----------------------|:--------------------------------------|
| `{"type":"error","code":"unauthorized"}`         | `Unauthorized`         | Invalid or expired token              |
| `{"type":"error","code":"forbidden"}`            | `Forbidden`            | Network rules deny the client address |
| `{"type":"error","code":"feature_disabled"}`     | `Feature disabled`     | `event_stream` is off                 |
| `{"type":"error","code":"too_many_connections"}` | `Too many connections` | Four sockets are already open         |
| ---                                              | `Auth timeout`         | No text frame within 5 seconds        |
| ---                                              | `Expected text frame`  | First frame was not text              |
| ---                                              | `Invalid auth message` | First frame was not an `auth` message |

A socket is closed with `1008` and the reason `Feature disabled` or `Permission denied` when the user loses the
feature or the account while connected, and with `User deleted` when the user disappears, and with `Unauthorized` when its
token is revoked. This is checked before every event and with every Ping of the server.

#### Frames

Every frame is JSON text with a `type` tag. The first frame is always:

```json
{"type":"connected","server_time":1763678400}
```

| Event                      | Frame                                                                                                                       |
|:---------------------------|:----------------------------------------------------------------------------------------------------------------------------|
| `stream_ended`             | `{"type":"stream_ended","uid":104,"virtual_id":1042,"reason":"kicked"}`                                                     |
| `failover_member_switched` | `{"type":"failover_member_switched","group_virtual_id":9001,"from_member_vid":2001,"to_member_vid":2002,"reason":"manual"}` |
| `recording_finished`       | `{"type":"recording_finished","id":"3f6a1e0c-...","state":"completed"}`                                                     |
| `connection_denied`        | `{"type":"connection_denied","max_connections":2}`                                                                          |
| `progress_changed`         | `{"type":"progress_changed","kind":"movie","item_id":20,"position_secs":90,...}`                                            |
| `progress_removed`         | `{"type":"progress_removed","kind":"movie","item_id":20}`                                                                   |
| `resync_required`          | `{"type":"resync_required"}`                                                                                                |
| `error`                    | `{"type":"error","code":"unauthorized"}`                                                                                    |

- `stream_ended`: one of the caller's streams ended; `reason` is `kicked` (replaced by another device), `preempted`
  (higher priority or capacity), or `stopped` (the caller ended it with `DELETE /api/v1/me/streams/{uid}`).
- `failover_member_switched`: an own active stream on a failover group moved to another member. Only target virtual ids
  are sent, together with `reason` (`upstream_error`, `upstream_eof`, `stall`, `underrun`, or `manual`). Requires
  `source_switch`.
- `progress_changed`: a watch position of the user was stored, by any device. The frame holds the record as in
  `GET /api/v1/me/progress/{kind}/{item_id}`. Requires `watch_progress`.
- `progress_removed`: a watch position was removed, by a device or because the limits dropped it. Without `kind` and `item_id` all of them were. Requires
  `watch_progress`.
- `recording_finished`: a recording of the caller or a visible shared recording reached `completed` or `failed`.
  Requires recording level `read` or higher; the visibility rule is the same as for the recording snapshot.
- `connection_denied`: one of the caller's connection attempts was refused; `max_connections` is the limit that applied.
- `resync_required`: the client fell behind the broadcast buffer. Refetch `/me/streams`, the recording snapshot, and
  the progress list you display, then continue.

Events are filtered per user; another user's stream end, switch, or private recording never appears. The server sends a
WebSocket Ping every 30 seconds and answers a client Ping with Pong; a client that stops reading is dropped after the
5-second send timeout. At most four sockets per user are open at once.

#### JavaScript example

The client opens the socket without a header and authenticates with the first message. Browsers cannot set an
`Authorization` header on a WebSocket, so this is the portable form.

```js
const token = localStorage.getItem("tuliprox_token");
const ws = new WebSocket(`${BASE_URL.replace(/^http/, "ws")}/api/v1/me/events`);

ws.addEventListener("open", () => {
  ws.send(JSON.stringify({ type: "auth", token }));
});

ws.addEventListener("message", (message) => {
  const event = JSON.parse(message.data);
  switch (event.type) {
    case "connected":
      console.log("event stream ready at", event.server_time);
      break;
    case "stream_ended":
      // The stream with this uid is gone; stop the player and re-list /me/streams.
      handleOwnStreamEnded(event.uid, event.reason);
      break;
    case "recording_finished":
      refreshRecordings();
      break;
    case "resync_required":
      refreshAllPlayerState();
      break;
    case "error":
      console.warn("event stream error", event.code);
      break;
  }
});

ws.addEventListener("close", (close) => {
  // Reconnect with exponential backoff; 1008 means auth or policy, so sign in again first.
  scheduleReconnect(close.code === 1008);
});
```

The stream is best-effort: it carries no replay buffer for slow clients. Treat `resync_required` and a reconnect as
"state may have changed" and refresh from REST rather than trying to reconstruct missed frames.

### 4.13 Split a shared stream

A shared stream costs one provider connection for several viewers. A user with `source_switch` can split an own shared
stream off into a dedicated connection, for example when the shared provider connection is flaky or when the user is
the last paying viewer and wants to keep watching. The answer holds the password of the user, so an administrator who
opened the web player as this user gets `403` instead.

```bash
curl -s -X POST "$BASE_URL/api/v1/me/streams/104/split" \
    -H "Authorization: Bearer $TOKEN" | jq .
```

```json
{
  "reconnect_required": true,
  "url": "/live/alice/example-password/1042.ts?dedicated=1"
}
```

The route requires `player_features.source_switch: true` (`403 feature_disabled` otherwise) and works only when:

- `uid` belongs to the caller and exists (`404 stream not found` otherwise);
- the stream is a live MPEG-TS stream; catch-up (timeshift), VOD, series, HLS, and DASH answer
  `409 split_unsupported_protocol`;
- the stream is shared (`409 stream_not_shared` otherwise);
- more than one viewer is attached (`409 stream_not_shared` when the caller is alone);
- the shared two-second switch cooldown has passed (`429 switch_cooldown` with `Retry-After`).

No provider connection is reserved by the call. The returned `url` is server-relative: prepend `scheme://host:port`,
not `web_ui_path`, because playback routes live at the server root. For a target with an Xtream output it is
`/live/<user>/<pass>/<vid>.ts?dedicated=1`; otherwise it is the M3U stream route
`/m3u-stream/live/<user>/<pass>/<vid>.ts?dedicated=1`. The marker `dedicated=1` is honoured only for users with
`source_switch`; for everyone else it is ignored, and playback joins or registers the shared stream as usual. Two
splits within two seconds, or a failover member switch within two seconds after a split, answer
`429 switch_cooldown`.

#### Recommended client flow: split then reconnect

1. Call `POST /api/v1/me/streams/{uid}/split` and read `url`.
2. Close the old playback connection first. The split does not pre-reserve capacity, so leaving the old stream open
   keeps the connection count high and admission may refuse the new one.
3. Open the returned URL with the same playlist credentials. It creates a new dedicated provider connection; existing
   admission rules (connection limit, priority, fallback slates) apply.
4. Re-read `GET /api/v1/me/streams` for the new `uid`; the old `uid` is gone.
5. On `429`, wait for `Retry-After` seconds and retry the split once. On `409 split_unsupported_protocol`, keep the
   shared playback instead of falling back to a second connection.

### 4.14 Plugin functions

A plugin can offer read-only functions to players. The host decides who calls them and resolves
every channel itself, so a plugin never learns who is calling and never handles virtual ids.

```bash
curl -s -X POST "$BASE_URL/api/v1/me/plugins/matchday/rpc/get-player-events" \
    -H "Authorization: Bearer $TOKEN" \
    -H "Content-Type: application/json" \
    -d '{"from":"2026-11-30","to":"2026-12-01","live_only":true}' | jq .
```

#### Access

A plugin function is reachable only when all of these hold:

1. The caller's plan allows `player_features.plugin_rpc` (default `false`).
2. The caller's target allows the Live cluster.
3. Plugins are enabled on the server and the plugin is installed, enabled and loaded.
4. The plugin's manifest declares the method with `audience: player` (a method written for the admin UI is not
   callable here).

`GET /api/v1/me/capabilities` lists every callable method under `plugin_rpc`. Show a plugin integration only when its
entry is present; do not hard-code a plugin id.

| Status | Body                 | Meaning                                                                                                                                                            |
|:-------|:---------------------|:-------------------------------------------------------------------------------------------------------------------------------------------------------------------|
| `200`  | JSON                 | The plugin's answer, with channel references resolved                                                                                                              |
| `400`  | JSON error           | The payload is not JSON                                                                                                                                            |
| `403`  | `feature_disabled`   | The plan does not allow `plugin_rpc`                                                                                                                               |
| `403`  | `cluster_disabled`   | The caller's target does not allow the Live cluster                                                                                                                |
| `404`  | `not_found`          | Unknown plugin, unknown method or a method not written for players                                                                                                 |
| `413`  | JSON error           | The payload exceeds 64 KiB                                                                                                                                         |
| `422`  | JSON error, `fields` | The payload does not match the method's input schema, or the plugin rejected it                                                                                    |
| `429`  | JSON error           | More than 30 calls per 60 s for this user and plugin, or more than 10 per second for the plugin (burst 20, shared by every caller of it); `Retry-After` in seconds |
| `500`  | JSON error           | `failed_reading_channels`: the caller's playlist could not be read                                                                                                 |
| `502`  | JSON error           | Plugin failed or timed out, bad or > 256 KiB answer, too many channel refs                                                                                         |
| `503`  | JSON error           | No plugin memory or instance slot is free right now                                                                                                                |

The caller's own gates answer first: a caller without `plugin_rpc` or without the Live cluster gets `403` for every
plugin and method, so the route never tells it which plugins a server offers. Only a caller that passes both gates
reaches the lookup, where `404` hides unknown plugins, unknown methods and methods written for the admin UI.

#### Channel references

A player function never returns a virtual id it computed itself. Wherever its answer carries a channel, it writes a
reference object:

```json
{"managed_channel_ref": {"destination": "target", "name": "Main TV", "id": "matchday-event-401547417"}}
```

`destination` is `target` (a managed channel the plugin added to the whole target) or `input` (one it added to a
provider input), `name` is the binding name the plugin reconciled under, and `id` is the managed channel id the plugin
returned from `reconcile`.

The host walks the answer once (at most 32 levels deep and 2000 references in all) and replaces each reference with
the channel of the **caller's own playlist**:

```json
{"channel": {"virtual_id": 120345, "name": "NFL: Lions @ Bears", "logo": "https://…"}}
```

`logo` is the image URL the target's own output publishes for the channel: a public destination as it is, a private
one as a link on this server, and none when the output policy blocks it or the channel has no logo. The virtual id is
the one the caller's Xtream or M3U playlist uses, so the client opens the channel with its normal stream URL. A
managed channel that sits in a failover group resolves to the group's virtual id: the id players actually see.

A reference resolves only when its binding is the caller's own target or an input that target consumes, the computed
item id is a live channel of the caller's playlist, and the caller's content filter allows it. Otherwise:

- inside an array (for example an event's `channels` list) the whole element is **removed**;
- anywhere else `"channel"` becomes `null` and the reference member is gone.

So `"channels": []` means the caller's playlist carries none of the event's channels; it is not an error. Input names,
provider ids and upstream URLs never appear in the answer.

Channel references are numbers and names of the caller's own playlist only: a reference to another target, another
plugin's channel or a channel the caller's filter hides is dropped, never resolved to someone else's channel.

#### Sports example

`/api/v1/me/sports` is not a route of its own; a sports plugin that declares `get-player-events` with `audience: player`
is called as `POST /api/v1/me/plugins/matchday/rpc/get-player-events`:

```json
{
  "events": [
    {
      "id": "401547417",
      "league": "nfl",
      "sport": "football",
      "name": "Lions at Bears",
      "start": 1764522000,
      "end": 1764534600,
      "status": "live",
      "period": 2,
      "clock": "03:12",
      "home": {"name": "Chicago Bears", "abbreviation": "CHI", "score": 14},
      "away": {"name": "Detroit Lions", "abbreviation": "DET", "score": 7},
      "channels": [
        {"kind": "event", "channel": {"virtual_id": 120345, "name": "NFL: Lions @ Bears", "logo": "https://…"}},
        {"kind": "team", "channel": {"virtual_id": 7001, "name": "DET Team TV"}}
      ]
    }
  ],
  "truncated": false
}
```

`channels` holds only the channels the caller can play. The Matchday fields (`status` values, racing and tennis fields,
`updated`) are described in [Matchday: Player API](plugins/matchday.md). `truncated: true` means the plugin capped the list; narrow the
date range or raise `limit`.

### 4.15 Sync

With `player_features.sync: true`, tuliprox stores end-to-end encrypted sync blobs so a user can link
any number of devices through one sync code. Blobs and device labels are sealed client-side: the server stores opaque
bytes and cannot read their contents. There is no device limit (`max: 0`).

All six routes require `Authorization: Bearer <token>` and `player_features.sync: true`. When the feature is
disabled for the caller, every route answers `403 Forbidden` with the plain-text body `feature_disabled`. Clients
discover support and the prefixed mount path (`{web_ui_path}/api/v1/me/sync`) from `sync` and
`sync_path` in `GET /api/v1/me/capabilities`.

#### Routes

Base path: `{BASE_URL}/api/v1/me/sync` (advertised as `sync_path` in capabilities).

| Method   | Route                  | Request headers                                                                                      | Responses and response headers                                                                                                                                                                                                       |
| :------- | :--------------------- | :--------------------------------------------------------------------------------------------------- | :----------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `GET`    | `/{id}`                | `X-Sync-Device`?, `X-Sync-Label`?, `If-None-Match`?, `X-Player-App`?                                 | `200` blob (`Content-Type: application/octet-stream`, `ETag`, `Cache-Control: no-store`); `304` (`ETag`, `Cache-Control: no-store`); `400`; `401`; `403` (`feature_disabled` or `X-Sync-Error: device-removed`); `404`; `429`; `500` |
| `PUT`    | `/{id}`                | `X-Vault-Token`, `If-Match`, `X-Sync-Device`?, `X-Sync-Label`?, `X-Sync-Revoke: 1`?, `X-Player-App`? | `204` (`ETag`, `Cache-Control: no-store`); `400`; `401`; `403` (`feature_disabled`, wrong token without `X-Sync-Error`, or `X-Sync-Error: device-removed`); `410`; `412` (`ETag`); `413`; `429`; `500`; `507`                        |
| `DELETE` | `/{id}`                | `X-Vault-Token`, `X-Player-App`?                                                                     | `204`; `400`; `401`; `403` (`feature_disabled` or wrong token); `404`; `429`; `500`                                                                                                                                                  |
| `DELETE` | `/{id}/device`         | `X-Vault-Token`, `X-Sync-Device`, `X-Player-App`?                                                    | `204`; `400`; `401`; `403` (`feature_disabled` or wrong token); `404`; `429`; `500`                                                                                                                                                  |
| `GET`    | `/{id}/devices`        | `X-Vault-Token`, `X-Sync-Device`?, `X-Player-App`?                                                   | `200` JSON (`Cache-Control: no-store`); `400`; `401`; `403` (`feature_disabled` or wrong token); `404`; `410`; `429`; `500`                                                                                                          |
| `DELETE` | `/{id}/devices/{slot}` | `X-Vault-Token`, `X-Player-App`?                                                                     | `204`; `400`; `401`; `403` (`feature_disabled` or wrong token); `404` (unknown sync or invalid `{slot}`); `410`; `429`; `500`                                                                                                        |

The optional `X-Player-App: <app>/<version>` header is accepted on every route, logged at debug level, and never enforced.
Error code `device-limit` (`403` with `X-Sync-Error: device-limit` and `X-Sync-Max-Devices: 0`) is only possible when
a non-zero limit is configured and is unreachable while `max` is `0`.

#### Value formats and limits

All header and path identifiers (except `{slot}` and `X-Player-App`) must use URL-safe base64 characters
`[A-Za-z0-9_-]`:

| Value                       | Format / length                 | Server handling                                                                                                                                                    |
|:----------------------------|:--------------------------------|:-------------------------------------------------------------------------------------------------------------------------------------------------------------------|
| Sync id (`{id}`)            | `[A-Za-z0-9_-]`, `22..=64` B    | Storage key; invalid value returns `400`                                                                                                                           |
| Write token `X-Vault-Token` | `[A-Za-z0-9_-]`, `32..=128` B   | Stored only as SHA-256 hex, compared in constant time; missing/invalid returns `400`, wrong `403` (no `X-Sync-Error`)                                              |
| Device id `X-Sync-Device`   | `[A-Za-z0-9_-]`, `16..=64` B    | Stored as 32-char lowercase hex truncated SHA-256; malformed returns `400` on `GET`/non-revoke `PUT`/`DELETE /device`, ignored on revoke `PUT` and `GET /devices`  |
| Device label `X-Sync-Label` | `[A-Za-z0-9_-]`, `40..=600` B   | Sealed client label stored for live devices; absent or malformed values are ignored, never `400`                                                                   |
| Device slot (`{slot}`)      | `[0-9a-f]{32}`                  | Matches `id` in `GET /{id}/devices`; invalid format returns `404`                                                                                                  |
| Encrypted blob (body)       | `29` B .. `4 MiB` (`4194304` B) | Stored and returned unchanged; `< 29` B returns `400`, `> 4 MiB` returns `413 Payload Too Large`                                                                   |

If `X-Sync-Device` is omitted on `GET /{id}` or `PUT /{id}`, the request still succeeds without device bookkeeping.
Omitting `X-Sync-Label` on later requests preserves the previously stored label for that device.

#### Versioning and ETags

Sync versions start at `1` on creation and increment by `1` on each `PUT`. The `ETag` header is the quoted decimal
version (for example `"1"` or `"7"`). `If-Match` accepts a single strong, weak, or unquoted decimal tag matching
`^(?:W/)?"?(\d{1,12})"?$`. `If-None-Match` accepts `*` or a comma-separated list of such tags.

- **Create (`If-Match: "0"`):** creates a new sync at version `1` and returns `204 No Content` with `ETag: "1"`. If the
  sync already exists (and has not expired), `PUT` checks `X-Vault-Token` first and answers `412 Precondition Failed`
  with `ETag: "<current>"` (or `410 Gone` if revoked).
- **Update:** `If-Match` is required on `PUT`; missing or unparsable values answer `400`. When the sync does not exist
  and `If-Match` is non-zero, `PUT` answers `412` with `ETag: "0"` (never `404`). When the sync exists, the token is
  verified before checking revoked state or the version, so a wrong token cannot probe the current `ETag`.
- **Conditional read:** on `GET /{id}`, an `If-None-Match` header containing `*` or any listed tag matching the current
  version returns `304 Not Modified` with `ETag` and `Cache-Control: no-store`. Unparsable tags are ignored.

#### Revoke and deletion

- **Revoke (`X-Sync-Revoke: 1` on `PUT /{id}`):** writes the final blob, increments the version, sets the sync to
  revoked, skips `X-Sync-Device` checks, clears all device records, labels, and removed-device entries, and shortens
  sync retention to exactly 30 days. Every subsequent `PUT /{id}`, `GET /{id}/devices`, and `DELETE /{id}/devices/{slot}`
  returns `410 Gone`. `GET /{id}` still returns the revoke blob (skipping device checks and expiry renewal) so offline
  devices can observe the reset.
- **Delete sync (`DELETE /{id}`):** requires `X-Vault-Token` and deletes the sync directory completely (`204`),
  including revoked syncs.

#### Device management

`GET /{id}/devices` requires `X-Vault-Token` (and optional `X-Sync-Device`) and returns JSON with
`Cache-Control: no-store`:

```json
{
  "max": 0,
  "idle": 2592000,
  "now": 1764590000,
  "devices": [
    {
      "id": "0123456789abcdef0123456789abcdef",
      "seen": 1764589900,
      "you": true,
      "label": "sealed_device_label_..."
    }
  ]
}
```

- `GET /{id}/devices` does **not** register the caller as a device; `devices` lists active devices sorted by `seen`
  descending, with `you: true` when `X-Sync-Device` is valid and matches `id` (`you: false` for all when absent or
  malformed). `label` is omitted when unset.
- `DELETE /{id}/device` requires `X-Vault-Token` and `X-Sync-Device` and removes the caller's device slot (`204`, even
  if not listed or if the sync is revoked) without blocking the device from rejoining later.
- `DELETE /{id}/devices/{slot}` requires `X-Vault-Token`, removes `{slot}` and its label (if present), and blocks that
  device hash for **30 days** (`2592000` s), even if the slot was not currently listed. Any `GET /{id}` or non-revoke
  `PUT /{id}` from a blocked device returns `403 Forbidden` with `X-Sync-Error: device-removed`.

#### Retention, rate limit, and storage

- **Retention:** an active sync becomes eligible for expiry after **90 days** without access plus up to **1 day**
  (daily access-time throttle); a reset (revoked) sync becomes eligible for expiry after **exactly 30 days**. A device
  becomes eligible after **30 days** plus up to **1 hour** (hourly seen-time throttle) and is pruned on load, and
  removed-device block entries expire after **30 days**. Eligible syncs are removed on access or by the next daily
  sweep, which also cleans orphan blob and temp files.
- **Rate limit:** **1200 requests per hour** per authenticated Player API user across all six sync routes.
  Exceeding the hourly window answers `429 Too Many Requests`.
- **Storage:** `<storage_dir>/sync/<sha256(sync id)>/` (`meta.json` and `blob-<version>.bin`), one directory per lowercase
  SHA-256 hex digest of the sync ID, written durably and atomically under a per-sync lock (total stored blob bytes are
  capped at 2 GiB; exceeding the cap or disk full maps to `507 Insufficient Storage`). Sync directories are keyed by
  sync ID rather than username, so multiple tuliprox accounts with `sync: true` that know the same sync ID and
  vault token share the sync. Disabling `sync` for one user returns `403 feature_disabled` on their requests
  while keeping the stored sync data intact.

## 5. Playback contracts

The player API manages sessions; playback itself uses the Xtream Codes and M3U endpoints. Both are de-facto standards,
so this section documents the URL shapes and tuliprox-specific behaviour, not every format field.

### Xtream Codes API

| Route                                                             | Purpose                                |
|:------------------------------------------------------------------|:---------------------------------------|
| `GET\|POST /player_api.php`                                       | Account info, categories, streams, EPG |
| `GET\|POST /panel_api.php`                                        | Compatibility alias                    |
| `GET\|POST /xtream`                                               | Compatibility alias                    |
| `GET /live/{user}/{pass}/{stream_id}.{ext}`                       | Live stream                            |
| `GET /movie/{user}/{pass}/{stream_id}.{ext}`                      | VOD stream                             |
| `GET /series/{user}/{pass}/{stream_id}.{ext}`                     | Series episode                         |
| `GET /{user}/{pass}/{stream_id}.{ext}`                            | Live stream, alternate form            |
| `GET /timeshift/{user}/{pass}/{duration}/{start}/{stream_id}`     | Catch-up stream                        |
| `GET /timeshift.php` / `/streaming/timeshift.php`                 | Catch-up query form                    |
| `GET /resource/live\|movie\|series/{user}/{pass}/{id}/{resource}` | Logos, EPG icons, and other resources  |
| `GET /token/{token}/{target_id}/{cluster}/{stream_id}`            | Token-addressed stream                 |

Handled `action` values on `player_api.php`: `get_account_info`, `get_live_categories`, `get_vod_categories`,
`get_series_categories`, `get_live_streams`, `get_vod_streams`, `get_series`, `get_series_info`, `get_vod_info`,
`get_epg`, `get_short_epg`, and `get_simple_data_table`.

`get_vod_streams` returns `year` (a string such as `"2019"`) for a movie when the catalog knows one: the year the
input states for the movie (Xtream `year` in the stream list or in `get_vod_info`, media server and NFO `year`),
otherwise the year of its release date. The key is omitted when neither is known. The release date in
`get_vod_info` stays as the input stated it, so the two can differ (for example production year 2019 and release
date 2020-01-10). An item override of the release date replaces the input year for that movie.

```bash
curl -s "$BASE_URL/player_api.php?username=alice&password=example-password&action=get_live_categories"
curl -s "$BASE_URL/live/alice/example-password/1042.ts"
```

`{ext}` selects the container. Use `.ts` for MPEG-TS and `.m3u8` for HLS; the playlist entry already contains the
correct extension. Playlist credentials can also be passed as `?token=<token>` instead of user/password.

`stream_id` is the virtual id from the playlist. `get_series_info` takes `series_id`, `get_vod_info` takes `vod_id`, and
`get_epg`/`get_short_epg`/`get_simple_data_table` take `stream_id`.

`get_short_epg` and `get_simple_data_table` use the target's local EPG when it exists and the channel has an
`epg_channel_id`. If the channel is absent from that guide, the answer is empty. Without a local guide or channel ID,
these requests normally go to the provider. A channel configured for VOD replay returns an empty listing instead
when its guide is unavailable; its timeshift routes return `404` rather than using the provider archive. The
timeshift routes also return unavailable for local TV channels and radio stations, which have no archive source;
they never fall back to the live stream. A channel with a
[generated guide](configuration/source.md#generated-epg) is answered from the local guide, not by the provider.

- `get_short_epg`: the current and next programmes, `limit` entries (default 4).
- `get_simple_data_table`: the catch-up table. It starts at the oldest programme that ends inside the archive window
  (`tv_archive_duration` days; for a failover group the longest archive of a playable member), or at the current
  programme when the channel has no playable archive. Each entry has `now_playing` (`1` for the programme on air) and
  `has_archive` (`1` for a programme that has ended inside the window). `limit` caps the entries (default 1000).
  For a [VOD-backed archive](configuration/source.md#use-the-vod-catalogue-as-an-xtream-archive), `has_archive` also
  requires access to both the live entry and the matched TMDB movie. Use the original UTC `start_timestamp` (Unix
  seconds) as the timeshift key to play the full movie. The text `start` in each row uses the user's EPG display time.
  The query parameters `start` and `end` are forwarded only when the provider answers.

### Recordings as Xtream VOD

A playlist user whose effective `player_features.recording` is `read`, `private`, or `shared` also accesses their
completed recordings through the standard Xtream VOD endpoints (`Feature F2`), alongside regular movies.

#### Prerequisites and gate

Recording VOD behavior is active when all of the following prerequisites are met:

1. Global DVR is enabled: `recording.enabled: true` in `config.yml`.
2. The user authenticates as an API proxy user defined in `api_proxy.yml` (the internal Web UI user is excluded).
3. The user's effective recording level is `read`, `private`, or `shared`.
4. The user's plan or credentials allow the `Video` output cluster (`output_clusters`).
5. The assigned target has an Xtream output in `source.yml`.

When any requirement is not met, the endpoints behave exactly as without DVR; no recording queue state is accessed.
The `skip_vod` input flag does not hide recordings.

#### Invariants and behavior

- **Synthetic category:** `get_vod_categories` appends the category `Recordings` with `category_id: "2000000000"`.
  If an upstream provider category already has ID `2000000000`, the provider category wins in both `get_vod_categories`
  and `get_vod_streams`, and no recordings are served.
- **Fast-path listing:** `get_vod_streams?category_id=2000000000` returns only visible completed recordings directly
  without scanning or parsing the upstream target playlist (provided the provider has no category `2000000000`).
- **Unfiltered listing:** `get_vod_streams` without `category_id` streams target playlist VOD movies first and appends
  visible completed recordings at the end.
- **Completed recordings only:** Only recordings with state `completed` are listed. A recording whose file was removed
  externally is still listed until the queue notices; playback of such a recording then answers like an unknown movie ID.
  Scheduled, running, paused, cancelling, failed, or cancelled tasks are neither listed nor playable.
- **Visibility rules:** Own private recordings are always visible to their creator. Shared recordings are visible only
  when the recording's source target matches the user's assigned target and the recorded channel passes the user's
  content and item-type filters.
- **Persistent stream IDs:** Each recording is assigned a persistent VOD stream ID sequentially starting at `1000000000`,
  stored with the recording task in the queue. Only IDs `>= 1000000000` are looked up as recordings. IDs are stable
  across restarts and never reused.
- **Lookup and fallback behavior:** An invisible or unknown recording ID answers like any unknown movie ID: playback
  returns the normal fallback response (e.g. `X-Tuliprox-Fallback: channel_unavailable`), NOT a bare `404`; `get_vod_info`
  for such IDs answers the normal empty info.
- **Playlist item precedence:** Target playlist items always take precedence over recordings. If a playlist movie has the
  same ID as a recording, the playlist item is returned and played; recordings are consulted only when no playlist item matches.
- **Connection accounting and throttling:** Playback via `/movie/{user}/{pass}/{id}.{ext}` counts as one user connection like
  a library file. It occupies 1 connection slot against the user's `max_connections` for the duration of the stream.
  Recording playback records no provider for the session (it plays from local storage) and consumes 0 provider connections.
  If `max_connections` is exhausted, playback is rejected with `502 Bad Gateway` (or custom error status),
  `X-Tuliprox-Fallback: user_connections_exhausted`, and `X-Tuliprox-Rejection: admission_rejected`.
  When stream throttling is configured (`throttle_kbps`), recording playback is throttled like library files.
- **Range and containers:** Playback supports RFC 7233 byte ranges (`Range: bytes=START-END`), returning `206 Partial Content`.
  The `Content-Type` header matches the recording file container: `video/mp2t` (`.ts`), `video/mp4` (`.mp4`), or
  `video/x-matroska` (`.mkv`).

#### Examples

##### 1. List VOD categories

```bash
curl -s "$BASE_URL/player_api.php?username=alice&password=example-password&action=get_vod_categories" | jq .
```

Response (`200 OK`):

```json
[
  {
    "category_id": "1",
    "category_name": "Action Movies",
    "parent_id": 0
  },
  {
    "category_id": "2000000000",
    "category_name": "Recordings",
    "parent_id": 0
  }
]
```

##### 2. List recordings in the VOD category

```bash
curl -s "$BASE_URL/player_api.php?username=alice&password=example-password&action=get_vod_streams&category_id=2000000000" | jq .
```

Response (`200 OK`):

```json
[
  {
    "num": 0,
    "name": "Evening News",
    "stream_type": "movie",
    "stream_id": 1000000000,
    "stream_icon": "",
    "rating": "0",
    "rating_5based": 0,
    "added": "1700000000",
    "is_adult": 0,
    "category_id": "2000000000",
    "category_ids": [
      2000000000
    ],
    "container_extension": "ts",
    "custom_sid": null,
    "direct_source": ""
  }
]
```

`added` is the Unix time of the recording completion as a string (e.g. `"1700000000"`).

##### 3. Query VOD item information

```bash
curl -s "$BASE_URL/player_api.php?username=alice&password=example-password&action=get_vod_info&vod_id=1000000000" | jq .
```

Response (`200 OK`):

```json
{
  "info": {
    "name": "Evening News",
    "duration": "01:00:00",
    "duration_secs": "3600"
  },
  "movie_data": {
    "stream_id": 1000000000,
    "name": "Evening News",
    "added": "1700000000",
    "category_id": "2000000000",
    "category_ids": [
      2000000000
    ],
    "container_extension": "ts",
    "custom_sid": null
  }
}
```

`duration` is `HH:MM:SS` (e.g. `"01:00:00"`), `duration_secs` is the number of seconds as a string (e.g. `"3600"`), and
`added` is the Unix time of the recording completion as a string (e.g. `"1700000000"`).

##### 4. Playback with HTTP Range request

```bash
curl -s -D - -H "Range: bytes=0-1048575" \
    "$BASE_URL/movie/alice/example-password/1000000000.ts" \
    --output part.ts
```

Response headers (`206 Partial Content`):

```http
HTTP/1.1 206 Partial Content
Content-Type: video/mp2t
Content-Range: bytes 0-1048575/524288000
Content-Length: 1048576
Accept-Ranges: bytes
Connection: keep-alive
```

##### 5. Connection limit rejection

When the user has already reached `max_connections` (for example, two active streams running):

```bash
curl -s -D - -o /dev/null "$BASE_URL/movie/alice/example-password/1000000000.ts"
```

Response headers (`502 Bad Gateway`):

```http
HTTP/1.1 502 Bad Gateway
Content-Length: 0
Cache-Control: no-store
X-Tuliprox-Fallback: user_connections_exhausted
X-Tuliprox-Rejection: admission_rejected
Connection: close
```

### M3U

| Route                                                    | Purpose                                         |
|:---------------------------------------------------------|:------------------------------------------------|
| `GET\|POST /get.php`                                     | Playlist download                               |
| `GET\|POST /apiget` / `/m3u`                             | Compatibility aliases                           |
| `GET /m3u-stream/live/{user}/{pass}/{stream_id}.{ext}`   | Live stream                                     |
| `GET /m3u-stream/movie/{user}/{pass}/{stream_id}.{ext}`  | VOD stream                                      |
| `GET /m3u-stream/series/{user}/{pass}/{stream_id}.{ext}` | Series episode                                  |
| `GET /m3u-stream/{user}/{pass}/{stream_id}.{ext}`        | Live stream, alternate form                     |
| `GET /m3u-stream/live/{user}/{pass}/{stream_id}/{file}`  | Native provider file (for example `index.m3u8`) |
| `GET /resource/m3u/{user}/{pass}/{id}/{resource}`        | Resources                                       |
| `GET /m3u-catchup/{token}`                               | Catch-up                                        |

```bash
curl -s "$BASE_URL/get.php?username=alice&password=example-password&type=m3u_plus"
curl -s "$BASE_URL/m3u-stream/live/alice/example-password/1042.ts"
```

The generated playlist contains absolute stream URLs with the user's credentials embedded. Treat a downloaded playlist
as a secret.

### HLS behaviour

An HLS entry URL is either `/live/{user}/{pass}/{vid}.m3u8` (target with Xtream output) or
`/m3u-stream/live/{user}/{pass}/{vid}.m3u8` (M3U-only target). The response is a media playlist.

- **Manifest polling.** Re-request the entry URL at the target duration. Do not cache a media playlist.
- **Opaque child URLs.** Segment, map, key, and resource URIs point under `/hls/shared/live/{proxy_session_id}/{lease}/...`
  and carry a lease id. Follow them exactly; do not construct them.
- **Identity.** An HLS playback is identified by a session token, not by the TCP connection. `GET /me/streams` exposes it
  as `session_token` when present; the `uid` stays stable across manifest and segment polls.
- **Source switch.** After a successful `failover-switch`, the next manifest carries `#EXT-X-DISCONTINUITY` and a higher
  `#EXT-X-DISCONTINUITY-SEQUENCE`. Continue with the same player pipeline.
- **Stop.** `DELETE /me/streams/{uid}` ends the session. The next manifest or segment request answers with the
  `hls_session_or_lease_expired` fallback.
- **Terminal responses.** When a session ends, HLS fallback and access-denial responses keep the diagnostic headers on
  every poll, so a client notices without reconnecting.

### Diagnostic headers

Stream responses carry diagnostic headers for admission, fallbacks, rejections, and stream identification. Browser clients
can read them because the CORS layer exposes them through `Access-Control-Expose-Headers`.

```http
HTTP/1.1 200 OK
Content-Type: video/mp2t
X-Tuliprox-Stream-Uid: 104
```

```http
HTTP/1.1 502 Bad Gateway
X-Tuliprox-Fallback: provider_connections_exhausted
X-Tuliprox-Rejection: admission_rejected
Cache-Control: no-store

```

`X-Tuliprox-Stream-Uid`:
On live MPEG-TS responses for users with Player API access: the `uid` of this connection in `GET /api/v1/me/streams`
(see [Matching own streams](#matching-own-streams)). Omitted for HLS, VOD, series, catch-up, and recordings, and for
users without Player API access.

`X-Tuliprox-Playback-Id` / `X-Playback-Session-Id` (request headers):
Optional client-generated playback identifier (1-128 visible ASCII characters, `X-Tuliprox-Playback-Id` primary with
`X-Playback-Session-Id` fallback) honored for users with Player API access. A new stream request carrying the same ID as
an active connection of the same user ends the older connection immediately and is admitted without counting it against
`max_connections` (see [Client-generated playback ID](#client-generated-playback-id)).

`X-Tuliprox-Fallback` values:

| Value                            | Meaning                                                  | Client action                                              |
|:---------------------------------|:---------------------------------------------------------|:-----------------------------------------------------------|
| `channel_unavailable`            | The upstream channel failed to start                     | Show a message; retry later or choose another channel      |
| `user_connections_exhausted`     | The user's `max_connections` is reached                  | Stop another own stream, or wait; retry after a slot frees |
| `provider_connections_exhausted` | All provider connections are in use                      | Check `/me/streams/joinable`, or retry later               |
| `low_priority_preempted`         | A higher-priority stream or recording preempted this one | Inform the user; do not retry immediately                  |
| `user_account_expired`           | The account expiry has passed                            | Re-login or renew; retrying cannot help                    |
| `provisioning`                   | The provider account is being provisioned                | Retry later                                                |
| `hls_session_or_lease_expired`   | The HLS session or lease expired or was terminated       | Start a new playback session                               |
| `maintenance`                    | The origin input is in maintenance mode                  | Retry later                                                |

`X-Tuliprox-Rejection` has one value: `admission_rejected`. It means the stream was refused before a body was produced
because the session could not be admitted (capacity, expiry, priority, or an internal registration failure). Treat it as
a hard refusal for this request: show the reason, back off, and retry later. It is not a signal to re-login.

HTTP status depends on configuration:

- With a configured custom video and `custom_stream_response.enabled` set to `true` (the default), a fallback is served as
  `200 OK` with an MPEG-TS body or an HLS manifest, plus `X-Tuliprox-Fallback` and `Cache-Control: no-store`.
- Without a usable custom video, the same condition answers with `custom_stream_response.error_status` (default `502`)
  and the same headers. The four admission reasons (`user_connections_exhausted`, `provider_connections_exhausted`,
  `low_priority_preempted`, `user_account_expired`) additionally carry `X-Tuliprox-Rejection: admission_rejected`.
- An internal admission rejection with no fallback asset answers `503` with `X-Tuliprox-Rejection: admission_rejected`.

For MPEG-TS the headers arrive with the initial response. A mid-stream preemption cannot change headers; the socket
closes. Reconnect and inspect the headers of the new request.

Playlist login failures on the Xtream/M3U routes use `api_proxy.yml`'s `auth_error_status` (default `403`), not the
Bearer `401`/`403` semantics of this API.

## 6. Error reference

| Status | Body                                                   | Meaning                                                                      | Client action                            |
| :----- | :----------------------------------------------------- | :--------------------------------------------------------------------------- | :--------------------------------------- |
| `400`  | `member not in group`                                  | Switch target is not a member                                                | Refresh the member list                  |
| `400`  | `invalid_from_timestamp` / `invalid_to_timestamp`      | EPG time is not a timestamp or RFC 3339                                      | Fix the parameter                        |
| `400`  | `to_must_be_after_from` / `window_exceeds_48_hours`    | Invalid EPG window                                                           | Fix the window                           |
| `400`  | `{"error":"recording_..."}`                            | Recording command rejected (see the create and rule tables)                  | Show the code; fix the request           |
| `400`  | `invalid_item_id`                                      | Watch progress item id is `0`                                                | Use a real Xtream id                     |
| `400`  | empty                                                  | Malformed sync id, token, device id, `If-Match`, or blob `< 29` B            | Fix the path, header, or body            |
| `401`  | text                                                   | Missing, invalid, expired, or revoked token                                  | Sign in again                            |
| `401`  | text + `X-Token-Refresh: required`                     | Stale permission schema or missing subject                                   | Refresh, then retry                      |
| `403`  | `feature_disabled`                                     | The plan does not allow this feature                                         | Hide the feature                         |
| `403`  | empty (or `+ X-Sync-Error: device-removed`)            | Wrong `X-Vault-Token`, or device removed for 30 days                         | Check vault token or re-link the device  |
| `403`  | `principal does not have the required role`            | `api_enabled: false`, `ui_enabled: false`, wrong role, or missing permission | Show a message; do not retry             |
| `403`  | `recording_forbidden` / `recording_missing_permission` | No DVR permission for this action                                            | Hide the action                          |
| `403`  | `recording_shared_not_administrator`                   | Shared visibility without `recording.share`                                  | Offer `private` instead                  |
| `403`  | `recording_rule_not_owner`                             | The rule belongs to another user                                             | Hide the action                          |
| `403`  | `recording_rule_private_not_allowed`                   | Enabled private rule while `private_recordings` is off                       | Offer `shared` instead                   |
| `404`  | empty or `stream not found` / `channel_not_found`      | Unknown, foreign, filtered, not a group, or unknown/expired sync             | Refresh lists                            |
| `404`  | `{"error":"recording_not_found"}`                      | Unknown recording id                                                         | Re-read the snapshot                     |
| `404`  | `{"error":"recording_rule_unknown"}`                   | Unknown recording rule id                                                    | Re-read the rule list                    |
| `403`  | `principal does not have the required role`            | Player API disabled globally (`player_api_enabled: false`)                   | Server administrator disabled Player API |
| `409`  | `switch_in_progress`                                   | A switch is running                                                          | Wait and retry                           |
| `409`  | `shared_stream_switch_refused`                         | Shared stream cannot switch exclusively                                      | Do not retry while shared                |
| `409`  | `{"error":"recording_idempotency_conflict"}`           | Same idempotency key, different body                                         | Use a new key or the original body       |
| `409`  | `{"error":"recording_in_deleting_state"}`              | Recording is being deleted                                                   | Wait; then refresh                       |
| `409`  | `split_unsupported_protocol`                           | Split is only implemented for MPEG-TS                                        | Keep the shared playback                 |
| `409`  | `stream_not_shared`                                    | Stream is not shared or has no second viewer                                 | Do not split                             |
| `410`  | empty                                                  | sync was revoked                                                             | Fetch final blob or delete the sync      |
| `412`  | empty + `ETag`                                         | sync `If-Match` version mismatch (current `"ETag"` returned)                 | Fetch latest version and merge           |
| `413`  | empty                                                  | Watch progress body exceeds 4 KiB or sync blob exceeds 4 MiB                 | Send a smaller body                      |
| `416`  | empty + `Content-Range`                                | Unsatisfiable range                                                          | Request a valid range                    |
| `422`  | `{"error":"recording_invalid_interval"}` and similar   | Live fields missing or on the wrong cluster                                  | Fix the body                             |
| `429`  | `switch_cooldown` + `Retry-After`                      | Manual switch or split cooldown                                              | Wait the given seconds                   |
| `429`  | empty + `Retry-After`                                  | Sign-in throttled                                                            | Wait the given seconds                   |
| `429`  | empty                                                  | Fifth concurrent `/me/events` WebSocket or > 1200 sync requests/hour         | Close unused socket or back off          |
| `500`  | `failed_reading_channels` / `failed_reading_epg`       | Server read failure                                                          | Retry with backoff                       |
| `500`  | `{"error":"recording_persistence_failed"}`             | Server-side persistence failure                                              | Retry with backoff                       |
| `500`  | `{"error":"recording_rule_partial_operation"}`         | Rule cancelled future recordings but the rule store failed                   | Re-read the rule list before retrying    |
| `501`  | `{"error":"recording_disabled"}`                       | DVR switched off                                                             | Hide the DVR UI                          |
| `502`  | fallback body + `X-Tuliprox-Fallback`                  | Fallback status (default) without a custom video, or a driver failure        | Follow the fallback table                |
| `502`  | `{"error":"too_many_channel_refs"}`                    | A plugin answer nested too deep or carried more than 2000 channel references | Ask for a smaller answer                 |
| `502`  | `{"error":"..."}`                                      | A plugin function failed, timed out or answered past its cap                 | Hide the integration, retry later        |
| `503`  | empty + `X-Tuliprox-Rejection: admission_rejected`     | Admission refused                                                            | Back off and retry later                 |
| `507`  | `{"error":"recording_disk_full"}` or empty             | Recording or sync blob does not fit on disk                                  | Free space, then retry                   |

## 7. End-to-end recipe

A minimal integration from sign-in to a source switch. The script uses `curl` and `jq`; it assumes a target with Xtream
output, named `main`, and a failover group channel.

```bash
#!/usr/bin/env bash
set -euo pipefail
BASE_URL="http://localhost:8901"
USERNAME="alice"
PASSWORD="example-password"

# 1. Sign in and keep the Bearer token.
TOKEN=$(curl -s -X POST "$BASE_URL/auth/token" \
    -H 'Content-Type: application/json' \
    -d "{\"username\":\"$USERNAME\",\"password\":\"$PASSWORD\"}" | jq -r '.token')
AUTH=(-H "Authorization: Bearer $TOKEN")

# 2. Discover what this plan allows.
CAPS=$(curl -s "$BASE_URL/api/v1/me/capabilities" "${AUTH[@]}")
echo "$CAPS" | jq '{recording, source_switch, joinable_streams, max_connections, active_connections}'

# 3. Find a channel and read its programme guide.
CHANNEL=$(curl -s -G "$BASE_URL/api/v1/me/channels" "${AUTH[@]}" \
    --data-urlencode "query=Sports" --data-urlencode "limit=1" | jq '.[0]')
VID=$(echo "$CHANNEL" | jq -r '.virtual_id')
curl -s -G "$BASE_URL/api/v1/me/epg" "${AUTH[@]}" \
    --data-urlencode "vid=$VID" | jq '.[0] | {title, start, stop}'

# 4. Start playback with the playlist URL. HLS uses .m3u8, MPEG-TS uses .ts.
curl -s -D - -o /dev/null "$BASE_URL/live/$USERNAME/$PASSWORD/$VID.m3u8"

# 5. Find the resulting stream and list its failover members.
UID=$(curl -s "$BASE_URL/api/v1/me/streams" "${AUTH[@]}" \
    | jq --argjson vid "$VID" -r 'map(select(.virtual_id == $vid)) | first | .uid')
curl -s "$BASE_URL/api/v1/me/streams/$UID/failover-members" "${AUTH[@]}" | jq '.members'

# 6. Switch to another member and wait for the next manifest poll.
MEMBER=$(curl -s "$BASE_URL/api/v1/me/streams/$UID/failover-members" "${AUTH[@]}" \
    | jq -r '.members[] | select(.current == false) | .member_vid' | head -n1)
curl -s -X POST "$BASE_URL/api/v1/me/streams/$UID/failover-switch" "${AUTH[@]}" \
    -H 'Content-Type: application/json' -d "{\"member_vid\":$MEMBER}"
echo "switched stream $UID to member $MEMBER"

# 7. Clean up: stop the stream and free the connection slot.
curl -s -X DELETE "$BASE_URL/api/v1/me/streams/$UID" "${AUTH[@]}" -o /dev/null -w '%{http_code}\n'
```

Notes on the recipe:

- Step 4 uses the playlist credentials, not the Bearer token.
- Re-read `/me/streams` after a reconnect instead of caching the `uid` forever.
- A `429` in step 6 means the two-second switch cooldown is still active; wait for `Retry-After`.
- If step 5 returns no stream, the playback request in step 4 did not reach the server with the same credentials. Check
  the response of step 4 for a fallback header before retrying.
