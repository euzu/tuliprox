# Radio Stations

A radio station plays the scanned music catalog as one continuous live stream. You define stations in a
`music_radio` input in `source.yml`. Each station has a filter over the catalog, a walk order, an encoded
format and bitrate, and an idle behavior. The input emits one live item per station; streaming that item
never reaches a provider. Listeners who join late hear the track that plays now, with ICY metadata for
clients that ask for it.

Stations need the music catalog from a scan directory with `content_type: music` under `library:` in
`config.yml` (see [Local Media Library](./local-library.md)) and a library scan. The station filter matches
catalog entries the same way target filters do (see [Music API](./music-api.md) for the catalog a station
sees). An empty filter plays every track.

Each station encoder is an `ffmpeg` process, so a standalone installation needs `ffmpeg` on `PATH`
before any station can start; without it, encoder startup fails and station streams answer `503`. The
Docker image already includes `ffmpeg` and needs no extra step.

## YAML example

```yaml
inputs:
  - name: radio
    type: music_radio
    radio:
      stations:
        - name: Jazz Night
          logo: https://example.invalid/jazz.png
          filter: Genre = "Jazz"
          order: shuffle
          format: mp3
          bitrate_kbps: 192
          idle: on_demand
        - name: Rock Classics
          filter: Genre = "Rock"
          order: sequential
          format: aac
          bitrate_kbps: 256
          idle: keep_running
```

Station names are unique per input (compared without case) and required. The bitrate stays between 64 and 320 kbit/s; an
`mp3` station must use one of 64, 80, 96, 112, 128, 160, 192, 224, 256, 320 kbit/s, the rates MP3 encodes exactly. Defaults:
`order: shuffle`, `format: mp3`, `bitrate_kbps: 192`, `idle: on_demand`. The `radio:` block is only allowed
on a `music_radio` input, and such an input needs at least one station.

## Web UI setup

In the source editor, drag a **Music Radio** input block onto the canvas and connect it to a target like
any other input. Open the block and use the stations table on the main page:

- **Add station** opens the station dialog with name, logo URL, filter, order, format, bitrate and idle
  behavior. The filter field reuses the filter editor with preview and validation.
- The row action menu edits or deletes a station. Names must stay unique and the bitrate must stay
  between 64 and 320; the dialog reports violations before you save.

The global cap for station encoders lives in **Settings > Config > Library** (General tab) as `max_radio_transcodes`
(default 4, see [Limits](#limits)).

## Where stations play

Every station appears as a live channel in each target that contains the input:

- **M3U, Xtream Codes and HDHomeRun outputs** list the station as a live channel with its name and logo.
- **Subsonic** lists stations in `getInternetRadioStations` with their live stream URLs. This list needs a
  `subsonic` output on the target.
- **Web UI music** shows a Radio shelf at the top of Home (when the target has stations) and a Radio page
  with every station. Playing a station uses the live player mode: no seek, no skip, no queue, no
  scrobble; the bar shows the now playing track, the station name and a Live badge, and the title refreshes
  every 15 seconds while the tab is visible. If a station stream fails twice in a row, playback stops with
  the station still loaded; pressing Play then fetches a fresh stream URL and resumes the station.
  `GET /api/v1/me/music/radio` answers the same station list
  with bound browser stream URLs. This list needs a `subsonic` output on the target as well.

The Subsonic and Web UI radio lists follow the music gate: the target needs a music input (`music_library` or
`music_radio`) and a `subsonic` output, otherwise both lists stay empty. Mixed targets still list stations as
live channels in their IPTV outputs either way. A target with only a `music_radio` input may carry a
`subsonic` output, IPTV outputs, or both.

Routing follows the source input and the original item URL, never the mappable target URL. A target
mapping that rewrites URLs therefore cannot divert a station to a provider or turn a live item into a
station.

## ICY metadata

Clients that send `Icy-MetaData: 1` receive ICY metadata blocks every 16000 bytes of audio. Each block
starts with a length byte (the block holds that many 16-byte units, padded with zeros) followed by a
`StreamTitle` with the current track as `Artist - Title`, and the response carries `icy-metaint: 16000`
alongside `icy-name`. Clients without `Icy-MetaData: 1` receive plain audio with `icy-name` and no
`icy-metaint` header.

One exception: while the title has not changed since the last block, the interval carries a zero-length
block instead (a single `0` length byte with no `StreamTitle` text). Clients must not expect a title
after every interval; the title changes only at track boundaries.

## Idle policies

What a station pipeline does while nobody listens:

| Policy | Behavior |
| --- | --- |
| `on_demand` (default) | Starts on the first listener, stops after the idle grace (30 seconds). The playout clock keeps ticking, so the next listener joins wherever the schedule now stands. |
| `pause_on_idle` | Stops after the idle grace but keeps the position. The next listener resumes the paused item at the paused offset. |
| `keep_running` | Never stops for idleness. The encoder runs even with zero listeners. |

## Limits

All station encoders together share the library `max_radio_transcodes` limit (default 4) in `config.yml`:

```yaml
library:
  max_radio_transcodes: 4
```

Listeners of one station share a single encoder process. Per-user `max_connections` applies to station
streams like to every other live stream: a user at the limit gets no new station connection. Lowering
`max_radio_transcodes` on reload lets running encoders finish but admits no new encoder until slots
free below the new limit. `HEAD` requests answer with headers only and never start a station, take a
connection slot, or evict a live connection; the reported codec is the one a
`GET` would join, so after a format reload the old codec is reported until the
boundary handoff installs the new format. Station stream responses are private and shared caches must not store them.

## Format changes on reload

Changing a station in the config and reloading applies format and bitrate changes at the next track
boundary while listeners stay connected. A format change (mp3 to aac or back) ends the existing listener
responses at that boundary because their content type changes; new listeners join in the new format. A
bitrate-only change keeps listeners connected on the same response. Changing the filter re-resolves the
station tracks at the next boundary, and changing the order rebuilds the schedule in the new order.
Removing a station (or disabling its input) stops the station, hides it from every list, deletes its
saved playout, and makes its stream URLs answer `404`.

## Troubleshooting

Station streams can answer `503` with a `Retry-After` header. The meaning depends on the cause:

- **No track matches.** The station filter matches no catalog track (or the catalog is empty). Fix the
  filter or run a library scan. `Retry-After` is 5 seconds.
- **Encoder limit reached.** Every `max_radio_transcodes` slot is busy with other stations. Raise the
  limit or wait for a slot. `Retry-After` is 5 seconds.
- **Encoder restarting.** The station pipeline failed and backs off before the next start.
  `Retry-After` carries the backoff seconds.
- **Station unavailable.** The pipeline could not start for another reason; check the server log for the
  station name. `Retry-After` is 5 seconds.
- **`ffmpeg` not found.** A standalone installation without `ffmpeg` on `PATH` cannot start any station
  encoder. Install `ffmpeg` so the server finds it at startup; the Docker image already includes it.

A station that does not exist in the target answers `404` instead. In the Web UI, a station card without a
now playing line means the playout has no current track (usually an empty collection); the stream itself
still answers audio once a track matches.
