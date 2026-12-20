# TV Channels

A TV channel plays the video catalog entries that match its schedule as one continuous 24/7 live
stream. You define channels in a `tv_channel` input in `source.yml`. The input emits one live item
per channel; streaming that item never reaches a provider. One encoder per channel serves every
viewer, whatever delivery format a client asks for.

Channels need the video catalog from an enabled scan directory under `library:` in `config.yml`
whose `content_type` catalogs video files: `auto`, `movie`, `series`, or `recording` (see
[Local Media Library](./local-library.md)) and a library scan. The schedule filter matches
catalog entries the same way target filters do.

## YAML example

```yaml
inputs:
  - name: tv
    type: tv_channel
    channels:
      - name: Prime
        number: 101
        logo: https://example.invalid/prime.png
        schedule:
          - collection:
              filter: Genre = "Drama"
            mode: flood
        profile:
          resolution: "1280x720"
          video_bitrate_kbps: 4000
          audio_bitrate_kbps: 192
        idle: on_demand
sources:
  - inputs:
      - tv
    targets:
      - name: tv
        output:
          - type: m3u
            filename: tv.m3u
```

The `sources:` entry attaches the input to a target; without it
the file does not load. The examples below are input fragments:
keep the target wiring from the example above when you copy
them.

Channel names are unique per input and required. `number` is the optional channel number (1 to
99999, unique within the input). `time_zone` takes an IANA zone name for fixed schedule starts. Defaults: `idle: on_demand`,
`resolution: 1280x720`, `video_bitrate_kbps: 4000`, `audio_bitrate_kbps: 192`, `hwaccel: none`. The
`channels:` block is only allowed on a `tv_channel` input, and such an input needs at least one
channel. A schedule `mode` or `start` mapping takes exactly one key (`multiple`, `duration` or
`fixed`, or the bare word form); any extra key is rejected when the config loads. Rebuilding a TV
channel from the Web UI rebuilds its targets from the current input data and does not rescan the
library, so it also works while the local library is disabled. Fixed starts are strict: a
`one`, `multiple` or `duration` block plays its committed items whole even when they overrun
the next fixed start, and that fixed block then takes its next wall-clock occurrence (the
following day for a daily start) instead of starting late. Only `flood` stops at the next
fixed start, and that bound applies only when the fixed block immediately follows the flood
block; a dynamic block in between lets the flood block fill the horizon.

A fuller example with a fixed start, a duration block (in minutes), and gap filling:

```yaml
inputs:
  - name: tv
    type: tv_channel
    channels:
      - name: Prime
        time_zone: Europe/Berlin
        schedule:
          - collection:
              filter: 'Genre = "Drama"'
            order: season_episode
            mode: { multiple: 3 }
            start: { fixed: "20:15" }
          - mode: { duration: 60 }
          - mode: flood
            order: shuffled
        filler: { filter: 'Year >= 2020', slate: error_slate }
```

## Delivery

Clients pick the delivery format by the requested extension; both formats share the one encoder of
the channel:

- `.m3u8` serves the HLS media playlist with sealed segment URLs, as before.
- `.ts` serves a continuous MPEG-TS stream (`video/mp2t`) for 24/7 playback, including HDHomeRun
  tunes, which present the channel as a `.ts` URL. One remuxer per channel (`ffmpeg -c copy`, no
  re-encode) feeds every TS viewer from a shared ring; a viewer joins at a clean PAT/PMT plus
  keyframe boundary with a lead of a few seconds, so playback starts fast without leaving the live
  edge behind. Subtitles are not part of the TS stream.

A TS viewer counts as a channel viewer exactly like an HLS viewer: the encoder runs while HLS or TS
viewers exist, and the stream counts against the user connection limit. Disconnecting a TS client
drops its reader at once and releases its viewer and remuxer counts; the remuxer itself stops after
a short grace once the last TS viewer leaves. When no transcode slot is free
(`max_channel_transcodes`), a cold channel start answers 503 with `Retry-After` for both formats.
`HEAD` requests answer with headers only after the channel, viewer session, and segment name are
validated, and never start the encoder or touch the viewer session.

With `idle: keep_running`, the encoder still starts lazily on first viewer playback or preview
(neither boot nor an admin restart before first playback starts it) and then keeps running
permanently after viewers leave; the TS remuxer still stops when its last viewer leaves and starts
again with the next one. Item boundaries in the schedule (discontinuities in the HLS playlist) do
not break the TS stream: the encoder timeline stays monotonic and the remuxer preserves it.

## Hardware transcoding in Docker

The official Docker image (`ghcr.io/euzu/tuliprox:latest`) is based on `linuxserver/ffmpeg:version-9.0-cli`
and includes hardware-capable `ffmpeg` and `ffprobe` builds with VAAPI, Intel QSV, NVIDIA NVENC,
and software `libx264` support. The image exists for `amd64` and `arm64`. Intel QSV and NVIDIA NVENC drivers
ship only in the `amd64` image; on `arm64` use `libx264` or VAAPI where the device supports it.

### CPU default (`libx264`) and `max_channel_transcodes`

Without GPU configuration, leave `hwaccel: none` (the default). Tuliprox encodes with `libx264`
(`veryfast` preset). Software H.264 transcoding is CPU-intensive (roughly 1 to 2 cores per 720p/1080p
stream depending on bitrate and source codec). Set `library.max_channel_transcodes` in `config.yml`
according to your host CPU headroom (default `2`):

```yaml
library:
  enabled: true
  max_channel_transcodes: 2
```

When all transcode slots are busy, a cold channel start answers HTTP 503 with `Retry-After`. If a
configured hardware accelerator fails to start on a channel, Tuliprox logs the failure and falls
back to software `libx264`.

### VAAPI (Intel and AMD GPUs)

Pass `/dev/dri` into the container and grant the container user access to the host `render` and
`video` group IDs. Find the host group IDs first:

```bash
getent group render video
```

Add `devices` and `group_add` to `docker-compose.yml` (replace `107` and `44` with your host GIDs):

```yaml
services:
  tuliprox:
    image: ghcr.io/euzu/tuliprox:latest
    devices:
      - /dev/dri:/dev/dri
    group_add:
      - "107" # host render GID
      - "44"  # host video GID
    volumes:
      - /opt/tuliprox/config:/app/config
      - /opt/tuliprox/data:/app/data
```

Enable `hwaccel: vaapi` on the channel in `source.yml` (placed at the channel level, not inside
`profile`):

```yaml
inputs:
  - name: tv
    type: tv_channel
    channels:
      - name: Prime
        schedule:
          - collection:
              filter: Genre = "Drama"
            mode: flood
        hwaccel: vaapi
```

### Intel QSV

Intel Quick Sync Video uses the same `/dev/dri` device and `group_add` settings as VAAPI. The image
bundles Intel `iHD` and `i965` media drivers. Set `hwaccel: qsv` on the channel in `source.yml`:

```yaml
      - name: Prime
        schedule:
          - collection:
              filter: Genre = "Drama"
            mode: flood
        hwaccel: qsv
```

### NVIDIA NVENC

Install the NVIDIA Container Toolkit on the Docker host so the runtime injects the host GPU driver
libraries and `nvidia-smi` into the container. Keep `NVIDIA_DRIVER_CAPABILITIES=compute,video,utility`
(pre-set in the image, shown below for clarity) and reserve a GPU device in `docker-compose.yml`:

```yaml
services:
  tuliprox:
    image: ghcr.io/euzu/tuliprox:latest
    environment:
      - NVIDIA_DRIVER_CAPABILITIES=compute,video,utility
      - NVIDIA_VISIBLE_DEVICES=all
    deploy:
      resources:
        reservations:
          devices:
            - driver: nvidia
              count: 1
              capabilities: [gpu, video]
    volumes:
      - /opt/tuliprox/config:/app/config
      - /opt/tuliprox/data:/app/data
```

If your Docker setup uses the legacy runtime key instead of `deploy.resources`, set `runtime: nvidia`
on the service. Then enable `hwaccel: nvenc` on the channel in `source.yml`:

```yaml
      - name: Prime
        schedule:
          - collection:
              filter: Genre = "Drama"
            mode: flood
        hwaccel: nvenc
```

### VideoToolbox (macOS only)

`hwaccel: videotoolbox` uses Apple VideoToolbox and is available only when running the native macOS
binary on Apple hardware. Linux Docker containers cannot access VideoToolbox.

### Verifying hardware acceleration inside the container

Run these checks against your running container:

```bash
# List available hardware acceleration methods and H.264 encoders
docker compose exec tuliprox ffmpeg -hide_banner -hwaccels
docker compose exec tuliprox ffmpeg -hide_banner -encoders | grep -E "vaapi|qsv|nvenc|libx264"

# Check VAAPI / QSV render nodes (run vainfo if installed on the image/host)
docker compose exec tuliprox sh -c 'command -v vainfo >/dev/null && vainfo || ls -l /dev/dri'

# Check NVIDIA GPU visibility (when using NVIDIA Container Toolkit)
docker compose exec tuliprox nvidia-smi
```

## Web UI

Admins can build, monitor and preview 24/7 TV channels directly in the Web UI without editing YAML:

- **Source Editor (`TV Channel` input block):** select library scan directories and manage the channel list
  (add, edit, delete). The channel dialog configures name, number, logo URL, IANA time zone, idle policy
  (`on_demand` or `keep_running`), output profile (resolution, video/audio bitrates, hardware acceleration
  mode), ordered schedule items with pointer drag-and-drop and keyboard reordering, and pad filler settings.
  Each schedule item and pad filler filter shows a live library match count from the backend while you type.
- **TV Channels status view (`TV Channels` in the sidebar):** polls live channel runtime state (`idle`,
  `starting`, `running`, `error`), active viewer count, currently airing item and progress bar. Per-row actions
  let operators open the video preview dialog (with HLS player and copyable HLS / MPEG-TS preview URLs), inspect
  a channel's guide timeline, trigger a pipeline restart (`system.write`), or edit the channel definition
  (`source.read` and `source.write`).
- **Guide preview:** shows a paged upcoming schedule timeline (`6h`, `12h`, `24h`, `48h`) built from the
  channel playout, highlighting the currently airing entry.
