# Stremio Addon Output

A `stremio` output exposes a target as a standalone Stremio addon. The target also carries an
`xtream` or `m3u` output, and the addon reads its catalog from that output. Each target with a
`stremio` output installs in Stremio as its own addon, with a distinct `id` and `name`, so two
targets appear as two separate addons.

Live channels appear as `tv`, movies as `movie`, and series as `series`. Playback goes through
the existing Tuliprox stream endpoints, so the normal proxy, failover, and connection handling
applies to Stremio playback as well.

## Configuration in `source.yml`

Add a `stremio` output next to an `xtream` or `m3u` output on the target:

```yaml
sources:
  - inputs: [my_input]
    targets:
      - name: sport
        output:
          - type: xtream
          - type: stremio
            name: "Tuliprox Sport"
            description: "Live sport from Tuliprox"
            stream_format: ts
```

| Parameter | Type | Required | Default | Meaning |
| :--- | :--- | :---: | :--- | :--- |
| `type` | Enum | Yes | | Must be `stremio`. |
| `name` | String | No | `Tuliprox <target>` | Display name of the addon in Stremio. |
| `description` | String | No | `Tuliprox target <target>` | Addon description shown in Stremio. |
| `logo` | String | No | | URL of the addon logo. |
| `stream_format` | Enum | No | `ts` | Live stream format: `ts` serves `.ts` URLs and sets `behaviorHints.notWebReady: true`; `hls` serves `.m3u8` URLs and suits Stremio web and mobile. Movies and series keep their original container extension. |
| `use_output` | Enum | No | `xtream` if present, else `m3u` | Backing output for the catalog: `xtream` or `m3u`. |

Constraints:

- A target takes at most one `stremio` output.
- A `stremio` output must pair with an `xtream` or `m3u` output on the same target. When
  `use_output` is set, that output must exist on the target.
- `stremio` is an IPTV output, so a target whose inputs are only `music_library` inputs cannot
  carry it.

The full output reference is in [source.yml](./source.md).

## User setup in `api-proxy.yml`

Stremio access uses token-only authentication. The user needs a per-user `token`:

```yaml
user:
  - target: sport
    credentials:
      - username: joe
        password: secret
        token: auth_token_abc
```

The token sits in the addon URL path instead of the IPTV username and password, because Stremio
syncs installed manifest URLs to its cloud. The IPTV password never appears in the manifest URL.

The normal per-user permissions apply to the addon automatically: `output_clusters`, bouquets,
the content filter, expiry and account status, and network access rules. Connection limits,
failover, and HLS proxy handling apply at playback time through the existing stream endpoints,
not inside the addon manifest, catalog, meta, or stream metadata requests. A user only sees the
content of the target assigned to that user.

Rotating or removing a user's `token` immediately blocks addon manifest, catalog, meta, and
stream requests for that user. The installed addon then stops working until the user installs
the new addon URL. Previously fetched stream and artwork URLs embed the user's IPTV credentials,
so rotate the user's password as well if a token leaks.

## Installing in Stremio

Install the addon with this URL:

```text
https://<host>[:port][/<server.path>]/stremio/<token>/<target>/manifest.json
```

The URL respects `server_info.path` from the server configuration and omits `web_ui.path`. Give
each user the URL with that user's `token` and the user's target name.

Each target with a `stremio` output installs as a separate addon, so a user with access to
several such targets adds one addon URL per target.

## Endpoints

All endpoints sit below `/stremio/<token>/<target>/`:

| Endpoint | Purpose |
| :--- | :--- |
| `/stremio/<token>/<target>/manifest.json` | Addon manifest with the catalogs of the target. |
| `/stremio/<token>/<target>/catalog/<type>/<id>.json` | One catalog page for `tv`, `movie`, or `series`. |
| `/stremio/<token>/<target>/catalog/<type>/<id>/<extra>.json` | Catalog page with extras such as `search` and `skip`; the page size is 100. |
| `/stremio/<token>/<target>/meta/<type>/<id>.json` | Item details: the current EPG programme for live channels, movie details, and the `videos` episode list for series. |
| `/stremio/<token>/<target>/stream/<type>/<id>.json` | Stream URLs that point to the existing `/live`, `/movie`, `/series`, or `/m3u-stream` endpoints. |

## Notes

- Open CORS headers (`Access-Control-Allow-Origin: *`) apply on `/stremio` routes, so Stremio Web
  and desktop webviews can read the addon.
- Handler responses (manifest, catalog, meta, stream, and errors) carry
  `Cache-Control: private, no-store`. `OPTIONS` CORS preflight is handled directly by the CORS layer.
- `HEAD` requests return the status and headers with an empty body. They take no streaming
  resources and make no upstream requests.
- Log output masks the token segment as `/stremio/***/...` when `log.sanitize_sensitive_info: true`
  (the default). Keep `log.sanitize_sensitive_info` enabled before sharing logs, because setting it
  to `false` leaves the original URL and user token visible in debug logs.
- The addon is stateless: catalogs page directly from the existing playlist stores, with no
  extra RAM caches.
