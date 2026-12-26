# Core Features

## Input side

Tuliprox can ingest:

- M3U / M3U8 playlists
- Xtream inputs
- local library content
- music library tracks (`music_library`) and internet radio stations (`music_radio`)

## Output side

Tuliprox can publish:

- M3U
- Xtream-style outputs
- HDHomeRun
- STRM Files
- Subsonic/OpenSubsonic (`/rest`) and the Web UI music API for music targets

That makes it usable both for IPTV players and for media-server-oriented workflows.

## Playlist processing

- filter channels and groups
- manage target-specific group bouquets in whitelist or blacklist mode from the Source Editor
- publish only a few chosen channels in a target, or add single channels to its groups, from the Explorer; the choice
  restricts only the kinds that are chosen
- let users pick their own groups in the Web UI, as whitelist or as blacklist that shows new groups by default
- let users order their Xtream categories (provider order, A-Z, Z-A, or custom)
- rename or normalize entries
- apply mappings and templates
- sort and regroup outputs
- merge multiple inputs into a curated target

## Runtime streaming

- reverse-proxy streams instead of redirecting them
- proxy M3U catchup and archive playback for template-based and native Flussonic HLS or MPEG-TS URLs
- keep provider account affinity where clients need it
- share live streams across users
- enforce user connection limits
- prioritize higher-value sessions over lower-priority traffic
- serve custom fallback videos for failure cases
- put inputs into maintenance mode: new streams get a maintenance video, the provider is not contacted
- persist optional stream history for per-variant connect/disconnect, startup-failure, and reconnect telemetry
- aggregate optional QoS snapshots from stream history to rank equivalent channel variants by reliability
- group equal live channels from several inputs into one channel with source selection and runtime failover, and
  correct or extend the groups in a Web UI editor or in YAML failover files
  ([Failover Groups](./configuration/failover-groups.md))
- play radio stations as continuous live streams (HLS and MPEG-TS) from the local catalog

## Metadata and library

- resolve VOD and series metadata
- probe stream capabilities
- scan local media
- combine local library content with IPTV-oriented outputs
- derive music names from folders, files, or a scan directory `name_pattern`, and fill missing music artwork
  from Deezer and missing years, genres and covers from MusicBrainz (both optional)
- edit music track metadata and covers in the Playlist Explorer (stored as overrides, files untouched)

## Operational features

Tuliprox also includes:

- scheduled playlist refreshes
- retain the last usable input and target playlists when an update unexpectedly produces no items
- hot config reload support
- provider failover and DNS-aware connection rotation
- integrated download and recording manager with provider-aware fairness, retries, and RBAC
- notifications and monitoring hooks
- optional [MCP server](./operator/mcp.md) (off and read-only by default) so AI assistants can inspect status, streams and
  history, with the same authentication and permissions as the REST API
- **Web UI** with monitoring and web-based configuration ability

The **Streams** page of the Web UI has a second tab, **Connections**. It lists every provider input with the
connections in use and the sum of its accounts (for example `3 / 10`); local libraries, radio, TV channels and staged inputs are left out. An input with
more than one account also shows a row for each account. A bar and a label show the load: a warning from 80 percent,
full once every usable account is at its limit, and `∞` without a limit. Disabled and expired accounts and disabled
inputs are marked. Connections that still run on them count as used, but they add nothing to the available number. An
account that was removed from the configuration stays listed until its last connection ends. The numbers arrive over
the WebSocket, no provider is asked. Without the right to read the configuration only the used numbers are shown.

## Access control

Tuliprox supports role-based access control (RBAC) for the Web UI:

- fine-grained permissions across 9 domains (config, source, user, playlist, library, system, epg, recording,
  maintenance)
- custom groups with configurable permission sets
- user-to-group assignments with union-based permission resolution
- compact bitmask encoding in JWT claims for low-overhead permission checks
- backward-compatible user file format
- Web UI admin panel for user and group management
- deleting a Web UI user refuses its tokens from that moment on, not only after they expire. Open `/ws` and `/ws/logs`
  sockets recheck their sign-in every five seconds and before an action; a revoked, deleted or password-changed sign-in
  closes them with a policy close

## Personal table layouts

The **Columns** strip at the inline end of each Web UI table opens an overlay panel.
Select columns with the checkboxes and reorder them with the handles using mouse or touch.
For keyboard control, focus a handle, press Space or Enter, move with Up/Down, and press Space or Enter again to drop it.
Escape cancels an active move; otherwise it closes the panel. Required fields remain visible.

**Save** stores the layout for your account. **Cancel** discards the draft.
**Restore defaults** resets the draft; save it to remove that table's stored overrides.
Changes made in another browser are detected when saving. The panel keeps your draft and lets you explicitly apply it again.
A token refresh preserves your layout; switching accounts clears the previous account's settings.
Without Web UI authentication, the installation uses shared settings and labels them accordingly.

Settings live under `<config_path>/user_settings/`, with separate `builtin`, `web`, `api`, and `local` directories.
Back up this directory with the configuration volume. Ordinary lowercase names stay readable; special bytes are percent-encoded,
and reserved or long names use a readable prefix plus a complete BLAKE3 hash.
Explicit account deletion removes that account's settings. Configuration reloads do not run a settings garbage collector.
After manually deleting and recreating an account while the server is stopped, remove its previous settings file yourself.
Edit settings files while the server is stopped; invalid files and unsupported versions are never overwritten by the UI.

Accounts CSV layouts are scoped to their header schema. Duplicate headers are distinguished by occurrence;
without semantic header IDs, exchanging two identically named headers cannot preserve their individual identity.
Ragged rows retain extra fields and show empty cells for missing values.
CSV files wider than 256 columns remain readable with the default layout and explain why saving a layout is unavailable.
Each settings file supports at most 64 stored tables and 256 KiB. Limit failures leave existing layouts unchanged.
