# Changelog

## Unreleased

- EPG: new `epg_sources` type `generated` builds a guide from the channel names of event and 24/7 channels
  (`channel_name`, `name_pattern` and `gap_fill` strategies). For such a channel `get_short_epg` answers from the local
  guide and no longer falls back to the provider's short EPG.
- Security: HDHomeRun basic auth validates credentials before checking device ownership so a valid account does not
  lose its throttle bypass on another device's port; player and Subsonic login throttling now use case-sensitive
  account keys so distinct accounts differing only by case do not share caps or blocks; custom URL redirects to a
  proxy's own host or IP are refused and proxy-host exemptions apply only when the request actually uses that proxy.
- Security: log sanitization masks credentials and access tokens on all registered credential and token routes
  (`/resource/...`, `/m3u-stream/...`, `/{username}/{password}/{stream_id}`, `/hls/...`, `/cvs/...`, `/token/...`,
  `/m3u-catchup/...`, `/provider/resolve/...`, `/stremio/...` and the `/api/v1` token and session routes), also with a
  trailing slash and on requests that match no route. On Unix, atomically written private files (`user.txt`, config
  files and internal state such as EPG XML, CSV and metadata files) are now created owner-only (`0600`), while NFO
  sidecars written next to the media follow the umask, so media servers under another account can read them; existing
  files keep their mode. Messaging templates load local files only from `<config_path>/messaging_templates/`; other
  paths stay literal text. With Web UI authentication off, `/api/v1` and `/auth` no longer send
  `Access-Control-Allow-Origin`, except the token-authenticated player routes (`/api/v1/playlist/webplayer`,
  `/api/v1/playlist/recording`, `/api/v1/player/stream`); player, M3U, HLS, Subsonic and Stremio endpoints keep `*`.
  With Web UI authentication off, `/ws` and `/ws/logs` also answer cross-origin WebSocket upgrades with `403`: `Origin`
  has to match `Host`, an `mcp.allowed_origins` entry, or the `X-Forwarded-Host` of a trusted proxy, so a reverse proxy
  that rewrites `Host` has to preserve it or send that header. With authentication on the login token guards the
  sockets, and clients without `Origin` stay allowed. Playlist and EPG URLs typed into the Web UI refuse loopback,
  link-local (including `169.254.169.254`), unspecified and multicast targets, also through redirects; private LAN
  addresses stay allowed. With an outgoing proxy the proxy resolves host names, so only address literals and `localhost`
  names are refused. `HEAD` on `/hls/shared/live/.../manifest.m3u8` answers from the published manifest without starting
  sessions or taking slots (`405` when there is none).
- Security: signed redirects with `bind_client_ip` now bind to the trusted client address, not to a client-chosen
  `X-Real-IP` or `X-Forwarded-For`; an unreadable forwarding header from a trusted proxy leaves the client unknown
  instead of counting as the proxy, so `network_access` denies it; failed player password and token lookups
  (`player_api.php`, `get.php`, `xmltv.php`, stream URLs, Stremio, HDHomeRun basic auth) are answered with `429` after
  repeated failures without running credential checks while blocked (refusals do not extend an active block, and lookups
  resume on expiry), remembering the last 16 distinct wrong or refused secrets per record so repeats beyond 16 count
  again and replayed refused secrets arm the block on their first failed lookup without counting twice toward the cap,
  while a previously working credential bypasses blocks until more than 50 distinct wrong or refused secrets are seen
  for its username at that address (keeping other users at the same address unaffected; token-only lookups share the
  address backoff for distinct failed tokens without refusal counting or the 50-secret cap, so proven tokens keep
  passing); the sign-in block per username now counts per client address, so a guesser
  cannot lock a user out from other addresses; IPv6 clients are throttled per `/64`; HDHomeRun basic auth compares in
  constant time.
- Security: empty or invalid `reverse_proxy.rewrite_secret` when `resource_rewrite_disabled: true` now falls back to
  the random per-process encryption secret instead of 16 zero bytes; `web_ui.auth.secret` values that are shorter than
  32 bytes or hold an unresolved `${env:VAR}` reference are replaced at runtime with a random per-process secret and an
  error in the log; `GET /api/v1/config` now masks `web_ui.auth.secret` and `reverse_proxy.rewrite_secret`, so
  `ConfigRead` users see only the mask, and restores them when saved back unchanged; a mask without a stored value is
  rejected on save; sample `config/config.yml` and `config/user.txt` no longer ship usable secrets or default accounts.
- Security (breaking): M3U catch-up and STRM resolve links are now bound to the user's credentials. After this update
  all previously issued links stop working: reload M3U playlists and run the STRM update again. Later links stop working
  after a password change or a user rename. STRM resolve links are signed with `reverse_proxy.rewrite_secret`; without
  a valid one they use a random key per process and break on every restart, so set a stable 32-character hex
  `rewrite_secret` before running the STRM update.

- Security: setup mode now requires a one-time `setup_token` logged at startup (and sent via `X-Setup-Token` on
  setup API routes), removes permissive CORS headers from the setup router, reduces `/healthcheck` in setup mode to
  `status` and `mode` only, restricts `template_path` inside the config directory, and creates setup config and user
  files with mode `0600` on Unix.

- Fixed: on phones, number fields such as the plan expiry picker open the digit keyboard, and the picker buttons are
  larger.
- Changed: clip detection on Live failover group members is now opt-in per input via `clip_detection.rules`
  (with optional channel filter and `content_length`, `header`, and `payload` conditions) and a Web UI tab in the
  input editor; before, every live failover member with a TS payload and a `Content-Length` up to 64 MiB was treated as
  a clip.
- Changed (breaking): renamed `plans[].trial.duration` to `plans[].expiry` (old `trial.duration` entries are still
  read and are written as `expiry` on the next save), added optional `plans[].status` for new users created on a plan without an
  explicit status, and removed automatic `Trial` status assignment from duration-based plans. `plans[].expiry` takes
  compound calendar durations in UTC with the units `y`, `M` (months), `w`, `d`, `h`, `m` (minutes) in this order,
  spaces allowed between parts (`6h`, `30m`, `1w`, `14d`, `2M`, `1y 6M 10d`, `1y6M10d6h30m`), or `unlimited` (old
  seconds values such as `60s` and numbers above 10000 are invalid).
- Added: the plan dialog in the Web UI has two buttons inside the expiry field: one sets `unlimited`, the other opens
  a picker with years, months, weeks, days, hours and minutes. The dialog also sets the plan status.
- Security: an upstream HLS playlist can no longer make the proxy read local files. A playlist loaded over the network
  may only name `http`, `https` and `provider` URIs; other references (for example `file:`) are dropped, while `data:`
  and `skd:` key URIs are now handed to the player unchanged. The HLS manifest and segment routes read a `file://` URL
  only from a library directory. A relative DVR path sent by a player can no longer switch the request to another
  scheme, host or port.
- Security: the Web UI status and log websockets (`/ws`, `/ws/logs`) are no longer served when the Web UI is
  disabled (routes are chosen at startup, so disabling the Web UI takes effect after a restart). Before, a headless
  setup answered them without any authentication, which exposed active users, client IPs, provider stream URLs and
  the log, and allowed ending streams.
- Added: Xtream provider-reported `max_connections`, `active_cons`, `status`, and `exp_date` visibility across
  playlist logins, `panel_api`, and an opt-in `AliasAccountCheck` schedule task (`options.alias_account_check`, default
  off, at most one login per run and one per account per 24 h), with `provider.account.mismatch` notifications,
  optional downward-only runtime connection clamping (`options.auto_lower_max_connections`), a
  `GET /api/v1/config/provider-account-info` endpoint, and Web UI indicators in the playlist inputs table and source
  editor.
- Fixed: `failover_groups.failover.slow_source_pct` now also catches a source that keeps stopping for a moment. One
  second at full speed reset the check, so such a source was never replaced; now it is reset once the source has
  caught up. When no other member can take over, playback goes on with the slow member instead of ending.
- Fixed: a live failover group member that answers with a short clip file instead of a live stream is skipped, and the
  length of the first member's body is no longer sent to the client, which stopped playback after a switch.
- Fixed: human-readable byte sizes and kbps rates now promote to the next unit when two-decimal rounding reaches the unit
  boundary (for example `1.00 MB` instead of `1024.00 KB`, `1.00 Gbps` instead of `1000.00 Mbps`).
- Fixed: rejected path traversal, absolute paths, and symlink escapes on the Web UI root file route when `web_ui.path`
  is configured (security issue reported by Ugur Celik (ucsurf)).

- Added a `stremio` target output: a target with an `xtream` or `m3u` output installs in Stremio as its own addon
  with a per-target manifest, token-in-path authentication, catalog search and paging, the current EPG programme
  as the live description, series episode lists, and `hls` or `ts` live streams via `stream_format` (`ts` sets
  `behaviorHints.notWebReady: true`). The `/stremio` routes send open CORS headers and reuse the existing
  `/live`, `/movie`, `/series`, and `/m3u-stream` stream endpoints.
- Fixed: reconnecting a live MPEG-TS failover group stream right after a manual switch stays on the chosen member for
  30 seconds instead of falling back to the default member.
- Improved: live MPEG-TS failover switches now emit spec-compliant discontinuity signaling (including adaptation-only
  marker packets on payload-only PIDs and on the first PCR packet), continuous per-PID continuity counters, and uniform
  PCR/PTS/DTS timestamp rebasing across members. Failover switch logs now record `stream_uid`, member ids, `reason`,
  and known codec/resolution transitions, and `failover_member_switched` player events now include `reason`.

- Matchday: separate feeds are now also recognised from a team name outside the matchup (for example
  `(Rockets In-Arena)`) and from a custom `feed_team` regex on `sources[]`, after the configured and
  built-in Home/Away badges.
- Fixed: Matchday with an empty `templates.art_base_url` (the default) no longer emits relative starter
  logo and artwork paths; event channels fall back to provider team or league logos, team channels fall
  back to provider team logos, and relative event programme and filler artwork is omitted. The
  `art_base_url` setup for a self-hosted `game-thumbs` server is documented.

- Fixed: an HLS stream no longer ends right after a failover when the new group member needs a moment for its first
  segments. Tuliprox now waits for them, at most 15 seconds.
- Fixed: a player that goes away before the provider answers no longer blocks a connection of its user for up to 30 minutes.
- Fixed: an empty M3U playlist no longer removes channels of an input that skips live, VOD or series.
- Fixed: a failed shared stream join no longer blocks a connection of its user either.
- Fixed: a user deleted while the list reloads after a failed delete no longer shows up again.
- Fixed: a sports table that fails to load after a rate limit shows Retry instead of loading without an end.
- Fixed: a shared stream that cannot be registered answers with 503 instead of 400, and waiting requests get its slot.
- Fixed: the rows of the catch-up loss report keep their order in playlists with more than 4096 items.
- Fixed: a metadata task that arrives in the moment an idle worker ends is no longer lost.
- Fixed: Easy setup shows and changes the server entry of the player and not always the first one.
- Fixed: the last page of the setup no longer waits without an end when a proxy does not answer.
- Fixed: saving `source.yml` no longer writes the `${env:VAR}` reference of another source over a value that is the same.
- Fixed: a config with a `${env:VAR}` reference in a text block at the start of a list entry can be saved again.
- Fixed: a text block elsewhere in the file no longer changes the quotes of a `${env:VAR}` reference on a save.
- Fixed: a new `reverse_proxy.trusted_proxies` reference to an empty variable stays in `config.yml`.
- Fixed: a refused save of `config.yml` names the field that is wrong and no longer a valid proxy url reference beside it.
- Fixed: the move of old settings into their blocks keeps the comment behind a setting that is dropped.
- Fixed: the first start leaves a read-only `config.yml` or `source.yml` unchanged and only logs what is outdated.
- Fixed: a storage directory that the setup saved is used at once and not only from the next start on.
- Fixed: saving user plans in the web UI keeps the `${env:VAR}` references of unchanged values in `plans.yml`.

- **Web UI saves keep `${env:VAR}` references in `config.yml` and `source.yml`.** Saving used to write the resolved
  values back, so a secret that the file held as a reference landed in plain text. An unchanged value now keeps its
  reference as written; a changed value is written as entered. A reference typed into a field is quoted when its
  expanded value needs it. The same holds for plugin settings, plugin updates and
  marketplace sources. A secret that an earlier save already wrote in plain text stays plain: replace it by its
  `${env:VAR}` reference by hand, and rotate it if it was shared.

- **Matchday lets go of a stream that carries another event.** Providers reuse a slot, with the same stream id, for the
  next event. A channel whose event lost its stream kept the slot and showed whatever the provider put there. It now
  keeps a stream only under the name that matched, and a pass that runs out of time examines renamed streams first.
- **Matchday finds international cricket again.** `cricket-test`, `cricket-odi` and `cricket-t20i` answered http 404,
  because ESPN has no league for a whole class. The task now reads the current tours and collects their matches. A Test
  keeps its channel over all its days, and a stream that states a later day of a Test matches it.
- **Matchday shows the days of a Test in the guide.** A Test was one programme from the first day to the end of the last.
  Each day of play now has its own programme, and the time between two days is pregame of the next day. The new template
  variable `{match_day}` names the day (`Day 2`).
- **Matchday guide filler follows the time settings.** The programmes before and after a match ignored
  `templates.show_timezone` and `templates.time_format_24h` and always showed the time zone and a 12-hour clock.
- **UI kit for plugin pages, delivered by the server.** Frame pages can load `_sdk/ui.css` and `_sdk/ui.js` next to
  `_sdk/bridge.js` and get the controls of the web UI in the theme of the app: buttons, icon buttons, inputs,
  checkboxes, selects (with optional search), tables, cards, tabs and dialogs as `tp-*` elements, with the web UI
  font at `_sdk/montserrat-regular.woff`. The theme of an open page follows a theme change at once. Element names,
  attributes, properties and events are stable, so a page keeps working without a rebuild of the plugin. Types are
  in `packages/plugin-ui-types`; the demo page of the `ui-demo` fixture shows every element.
- **Config blocks for the custom stream response and the interner GC.** `config.yml` now holds
  `custom_stream_response:` (`enabled`, `path`, `timeout_secs`, `error_status`) and `interner_gc:`
  (`interval_secs`, `min_pool_size`) instead of the six flat keys. At the first start with automatic
  writes on, the file is rewritten once with a backup: comments, order and `${env:VAR}` references
  stay, and a file without the old keys is never touched. The old keys still work but are deprecated;
  a value in the block wins over the old key of the same field, and the log names the old keys that
  stay in the file. An older version does not know the new blocks and refuses a file that uses them,
  so convert the blocks back to the flat keys before a downgrade.
- **Replace target contents when all inputs are disabled.** `POST /api/v1/playlist/update` with `replace_target_contents: true`
  and explicit `target_ids`, as well as a disabled input card in the Web UI, can clear targets whose inputs are all disabled
  without downloading anything. Schedules of type `PlaylistUpdate` accept `replace_target_contents: true` (default `false`)
  to publish the run's result across every output of each active or listed target and clear disabled-only targets. An enabled
  input that fails (network/HTTP error, refused account, empty response or quality gate) never empties a target: the
  replacement fails and existing data stays active. Only a forced update, which skips the quality gate, accepts an
  empty response as the new content, and not for M3U inputs: an empty M3U playlist always keeps the old data.
- **Template, Sports Enricher and Matchday pages now use the UI kit.** Their buttons, inputs, selects, tabs and tables
  are the `tp-*` elements of `_sdk/ui.css` and `_sdk/ui.js`; the pages keep only their layout styles. Matchday drops
  its bundled font file and uses the web UI font of the kit. **Add alias** and **Save correction** in Matchday work now;
  the sandbox of the page blocked them before.
- **Setup wizard with Easy and Expert mode.** *Easy* needs four steps: administrator, source, player access and finish.
  *Expert* has every step as before; changing the mode keeps the entries. **Test source** checks address and
  login and names the problem. The server then starts without a manual restart and loads the playlist once, and
  the last page shows the address and login for the player. *Easy* also adds a daily playlist update at night.
- **The setup wizard shows up again.** On a new installation the page stayed empty, because the setup server did not
  deliver the scripts folder of the web UI. Affected are builds since 2026-12-24.
- **Faster playlist updates with less memory.** Trees are written in one pass, items are filtered while they are read and
  groups are built in place. A test with 250,000 entries took 18 instead of 50 seconds with `disk_based_processing` and
  12 instead of 18 seconds without it, with a lower memory peak in both cases. Merging the EPG of a target no longer
  holds up other requests.
- **One failing task no longer ends the server.** A programming error in a background task or a request is logged and
  ends only this task; until now it stopped the whole process.
- **Panel API keeps accounts in the CSV file.** Renewing an account changes only its own row of the batch file, and a
  parked account stays in the file with its state.
- **Explorer next to EPG in the sidebar.** *Explorer* and *Metadata queue* changed places, so *Explorer* and *EPG* are
  neighbours.
- **HLS start gives the account back.** When a player left while its HLS stream was being prepared, the provider account
  could stay in use until the server restarted.
- **Finished metadata workers leave the list.** They stayed listed until the next task of their input arrived.
- **Icons take the text color.** Icons without a color of their own were black, for example in the search field of the
  plugins page.
- **Plugin runtime update.** wasmtime moves to 50.0.5, which closes several security holes in the plugin sandbox, among
  them RUSTSEC-2026-0634 and RUSTSEC-2026-0637.
- **Favourite teams on the shelf.** Users with `web_player` can save up to 100 favourite teams under
  `/api/v1/me/shelf/teams` by their Matchday team key (`espn:football:12`), with the name and league of the team. A user
  moved to another target keeps them; a deleted user loses them. The new **Sports** page of the web player shows the
  Matchday events of a day when the capabilities list `get-player-events` for the user: league chips, the plugin's days
  from yesterday to five days ahead, and the events under Live, Later and Finished with favourite teams first. A star
  saves or removes a team at once; the home page shows a *Live sports* row behind *On TV now*. When the capabilities
  also list `get-player-standings`, a *Games*/*Tables* switch heads the page: the cached table of the chosen league in
  its provider groups, with the note legend and the update time and a star per row as on the cards. A team name in a
  table or on a card opens the team's season inside the page when `get-player-team-season` is listed too.
- **Matchday player answer with league list and team keys.** `get-player-events` now lists every league it reads under
  `leagues` (code, name, short name and logo, also for a league without an event in the range) and carries the stable team
  key as the `id` of `home` and `away`. The same club keys alike in its league and in a cup.
- **Matchday league tables and team seasons for players.** The new player methods `get-player-standings` and
  `get-player-team-season` answer the league table of a configured ESPN league and the played and coming games of one
  favourite team. The table comes only from the cache the `refresh-schedules` task fills (one request per league per
  hour); a season may reach ESPN, bounded by a three-hour cache, at most 20 fetches in 10 minutes for the whole plugin,
  the ESPN backoff gate and a short timeout per request, with a stale season served when no fetch is allowed.
- **Stalker portals get the configured device identity.** Serial number, device ID, device ID 2, signature and device
  profile of a Stalker input are now sent with `get_profile`; until now they were saved but had no effect. Empty fields are
  not sent and not made up. An alias with a MAC address of its own does not take the serial number, device IDs and
  signature of its parent. The debug log tells whether the portal answered with an empty profile.
- **Expiring accounts at a glance.** The dashboard has a card with the provider accounts and users that expire within
  the next days (`web_ui.expiry_days`, default 7). The messages `user.expiring` and `user.expired` tell about users once
  per date, and `messaging.expiry.daily_summary` sends one summary a day with both. `messaging.expiry.warn_days` sets how
  early the messages come, also for provider accounts (default 3 as before).
- **Mapping and template files are picked from a select.** On a phone a file with many names pushed the other files out
  of the list, so only the first one could be opened. The select replaces the list on all screens and leaves the whole
  width to the text.
- **The web player remembers a member it cannot decode.** The server keeps the codecs it saw in a live channel for
  seven days and skips such a member at the next start of its failover group, instead of trying it again and
  failing in the browser. The browser itself also remembers a member it could not decode until that member plays
  for five seconds. A member picked by hand is always tried.
- Fixed: the stream history shows a stream the viewer stopped or switched in the web player as closed by the client, not
  as kicked, and has the country of the viewer also for failed connections.
- Fixed: the shortcut help of the web player lists only the keys that work for what plays. The arrow keys jump in films,
  episodes, recordings and past programmes, not in a live channel.
- Fixed: posters in the web player no longer stay empty after fast scrolling. A poster is loaded only while its card is
  visible and is tried again after a failed load. The server counts a running poster download against its limit per host
  until the download is complete, so fast scrolling cannot flood the provider.
- Fixed: input, select and search fields keep their height when the space runs short. On a phone the file select of the
  mappings and templates was squeezed to nothing.
- Fixed: Firefox shows the slim scrollbars of the theme instead of its own light ones.
- Fixed: a Web UI user who loses the right for the status or the log stays signed in. Only that view stops, before the
  page went back to the sign-in.
- Fixed: a new order or policy of a failover group that was saved while a playlist update ran is used right after the
  update, not only after the next one.
- Fixed: the source of a shared failover stream stays known after the viewer who started it has left. After a switch by
  hand every web player on this stream goes on with the new source.
- Fixed: `stream_history.filter` and `web_player.progress_filter` may contain `${env:VAR}` when they are saved in the Web
  UI, and count at once, also with `config_hot_reload` off.
- Fixed: a picture whose download broke off is no longer kept in the resource cache as a cut picture.
- Fixed: deleting a user runs every cleanup step even when one file cannot be removed, reports all failures together, and
  still sends the deletion event. A new account with the same name clears leftover settings, watch progress, favourites and
  teams first and is refused when a leftover cannot be cleared, so it never inherits the deleted account's data.
- Fixed: the user list shows the connections of the plan for users without an own limit, not an unlimited sign. In the user
  form the field is empty while the limit comes from the plan. An edited plan shows in the list at once.
- Fixed: live TV in the web player has a slim bar of its own over the picture, with pause, stop, sound, previous and next
  channel, source, programme guide and full screen. It takes the place of the buttons below the picture and hides after
  three seconds; before it stayed in full screen and covered much of the picture. The position and the time, which mean
  nothing for a channel, are gone.
- In full screen the channel list lies over the picture, only as wide as its names and with the picture showing
  through. It opens at the running channel and closes when one is chosen. Fixed: it did not scroll on a phone held
  sideways.
- Live TV leaves more room for the channels and the programme guide. Search and the EPG button share one line and fold
  away with the days of the guide. On a phone they start folded, and the browser remembers the choice. The group is no
  longer named twice. Fixed: beside a wide guide the last buttons of the player bar were cut off.
- Fixed: the full screen button of the browser works for movies and recordings in Firefox, before it went back at once.
- Fixed: a search by rating finds what is shown, also for ratings like 6.35. Series keep the time they were changed when
  the provider leaves it out of the details.
- Fixed: the web player no longer holds its place at the provider while the tab is in the back/forward cache. It stops
  the stream and saves the position on leaving, and starts the title again where it was on coming back.
- Fixed: a movie that broke off early is not marked as watched any more when the viewer leaves the page and comes back.
- Fixed: a deleted Web UI user loses access at once. Requests with its token are refused from the deletion on instead of
  staying valid until the token expires.
- Fixed: the `/ws` and `/ws/logs` sockets check a token like the HTTP requests do. A revocation, a changed password, a
  deleted user or withdrawn rights end a running socket within five seconds instead of leaving it open.
- Fixed: a user who is moved to another target no longer keeps favourites and positions of movies and episodes of the
  old one, whose ids belong to other titles there. Positions of recordings stay.
- Fixed: `rate_limit` no longer believes `X-Forwarded-For` from everybody. It finds the client like the other checks,
  with `reverse_proxy.trusted_proxies`.
- Fixed: the web player no longer stops in films whose keyframes are more than ten seconds apart. The server cut them
  between two keyframes, where a browser cannot start.
- **The long config pages now use tabs.** Main, API, log, messaging, Web UI, recording, metadata update, library and
  Subsonic group their settings into tabs, like the reverse proxy page. Every setting stays on its page, and the
  active tab stays when you switch between viewing and editing. The credential generation tab shows one card each for
  username, password and token, without boxes inside boxes.
- **Play an entry right from the lists.** Administrators with the playlist read permission get a Play button on the
  cards of the streams view and a Play entry in the menu of the playlist explorer. It opens the channel, movie or
  episode in a dialog with the player of the Web UI. Nothing is loaded from the provider before the button is pressed,
  playing can use a provider connection.
- **Live TV with an "All" view and channel search.** The web player lists every visible channel under "All" in
  playlist order, above the groups with the total count. A search field beside the group heading filters the
  channel list and the programme guide by channel name, inside the open group or over all channels. The guide has
  a "Now" button that opens today at the current time.
- **Programme panel and stop button in the web player.** Live TV shows the running programme when a channel
  starts, with its start and end times. A guide button on the picture opens the programmes of the channel: the
  running one with its progress and description, then the upcoming ones. The player bar has a stop button for
  live TV, films and recordings.
- **Watch TV, movies and series in the Web UI.** Users with `player_features.web_player` get a player of their own: a
  home page with what they watched, their favourites and new titles, a search over everything, live TV with groups,
  channels and an optional programme guide, and movies and series as posters with details. `web_player.max_streams`
  limits how many streams run at the same time. Channels without HLS are cut into HLS by the server, and sound the
  browser cannot play is converted with ffmpeg.
- **Groups from the collections of a media server.** `media_server.collection_groups` moves the titles of matching
  collections of Plex, Emby, Jellyfin and Silo into groups of their own, for example all titles of "Netflix Movies" into
  the group "Netflix". The rules can be edited in the source editor.
- **Go on where you stopped.** The web player saves the position of movies and episodes for users with `watch_progress`
  and offers to resume or to start from the beginning. Titles you have not finished stand first on the home page.
- Administrators open the web player from the menu and choose the user to watch as.
- **Breaking for Player API clients:** the Xtream account info no longer has the deprecated field
  `server_info.player_api_path`. Read the response header `X-Tuliprox-Player-Api-Path`, which carries the same value.
- **Watch progress in IPTV apps.** Start a movie, episode or recording in the web player and go on in an app on the TV, or
  the other way round. Apps that support it get the "continue watching" list without the web player right, are told at
  once when a position changes on another device, and can send a position later without overwriting a newer one. After an
  episode the list holds the next one. The player API guide describes what an app has to do.
- The home page of the web player also shows what is on TV now and your newest recordings.
- The web player has full screen, picture in picture, keyboard shortcuts and buttons for the previous and next channel,
  and starts the next episode when one ends. In full screen the bar lies over the picture, a double-click toggles
  full screen, a swipe changes the channel on a phone, and the channel list chooses the group too.
- Movies and series in the web player can be sorted by title, rating, year and the time they were added, and searched by
  title, rating and year, also with a regular expression.
- The details of a movie or series show more titles of the same genre or group.
- **Watch recordings in the Web UI.** The web player has a page with the finished recordings a user may watch. Transport
  stream files can be watched from any position, and sound the browser cannot play is converted. With watch progress
  switched on for the user, a recording goes on where it was left, also in another player of the same user.
- **Watch past programmes in the Web UI.** On channels with an archive, the programme guide of the web player goes back
  day by day, and a click on a past programme plays it. A bar below the picture jumps to any point of the programme.
- **Watch MKV films in the Web UI.** Films and episodes the browser cannot open, or whose sound it cannot play, are put
  into HLS with ffmpeg while they play. The picture is never converted, so this needs little CPU. The bar below the
  picture jumps to any point of the film.
- When the browser cannot play the source of a failover group, for example a 4K picture, the web player goes on with the
  next source it can play. Users with `source_switch` can also choose the source of a channel from a menu in the player.
- The web player lets you choose the sound track and subtitles of a stream and remembers the languages for the next one.
- The web player fits a phone: the picture on top, groups in one line, larger buttons. The programme guide can be used
  with the arrow keys, `Home`, `End` and `Enter`.
- The player features of a user and of a plan stand in one order: API and web player with watch progress, streams,
  recordings, music.
- **Clearer streams view.** Every stream has the same layout, however many users watch it: the viewers stand below each
  other with their address, country, duration, data rate and player in fixed columns. On phones they become blocks.
- The streams view now shows the column headings of the clients for every stream, also with one client, and its counts
  say clients instead of viewers. Switching the source of a failover stream is a button at the active source of the
  card; the sources are loaded when the button is clicked.
- **Connections tab on the Streams page.** Next to the active streams, the page now lists the used and available
  connections of every provider input and its accounts. A bar and a label show the load: a warning from 80 percent,
  full at 100 percent. The card "Active provider connections" shows both numbers too. Disabled and expired accounts
  are marked and add nothing to the available number.
- A new order or policy of a failover group with rules is used right after saving, like that of a group of fixed channels.
  Removing a corrected order works at once too. No playlist update is needed any more, only the playlist entry follows with
  the next one.
- The resolved members of a failover group show the playlist group a channel came from in a column of their own, next
  to the title. The column can be hidden in the column settings.
- **Streams keep running smoothly during playlist updates.** Updates run on threads of their own with a low priority, so
  a running stream comes first. On servers with one or two cores, streams could stutter during large updates.
- The EPG page shows all channels of a group. It loads more while scrolling instead of stopping at 1000.
- A scheduled run that joins a job already waiting in the queue now sends its failure message too. A pause of a job
  queue that cannot be stored is reported and written again later.
- **Movie and series details no longer wait for the background update.** While the server resolved details of an input,
  a client that asked for the details of one title had to wait until the current batch was stored. With a delay between
  the requests this took minutes. The input file can now be written during that delay.
- **Matchday finds games on normal channels.** Channels listed under `sources[].linear`, such as ESPN 2, are searched by
  their guide titles, and a game's event channel gets them as one more stream.
- **The YouTube input can sign in.** With the `yt-dlp` resolver, `ytdlp_cookies_file` names a `cookies.txt` on the server.
  This helps when YouTube answers "Sign in to confirm you're not a bot". The plugin page explains how to export the file.
- Plugins with managed channels can read titles and times from the stored guide of a target (`guide-programmes` in
  `host-v1-4`).
- Plugin HTTP requests can carry a total timeout (`total_timeout` in the plugin SDK) beside the per-phase
  `timeout`: the whole send, body included, ends after the given duration.
- **Pause a job queue.** Each queue on the Jobs page can be paused and resumed, also over the API and MCP. Running jobs
  finish, waiting ones stay. A pause survives a restart, and scheduled runs that fall into it are made up once.
- **What's new on the dashboard.** A card shows the headlines of the newest changelog entries and marks the ones this
  browser has not shown yet.
- The filter editor in the Web UI colours fields, operators, templates and plugin calls while typing.
- New dark theme Graphite: neutral dark grey without a blue tint.
- The Plugins page leaves more room for the plugins: the whole page scrolls on a phone, and the update settings are closed
  until needed.
- The input filter of the metadata queue is a selection instead of a text field.
- Selected targets on the update page are green in every theme, and the Failover Groups page uses the common button colours.
- Fixed: the MCP tools `list_mapping_files` and `list_template_files` no longer cut a long answer. They leave the texts
  out then, and `name` reads a single file.
- Artist images from TheAudioDB and fanart.tv for artists that still have none (`subsonic.artist_images`).
- Artist biographies and similar artists from Last.fm for `getArtistInfo` and `getArtistInfo2` (`metadata_update.lastfm`, uses the scrobbling API key).
- The Jobs page can select waiting and running jobs and cancel them together after one confirmation.
- Fixed: a failover group whose representative has no catch-up but a member does now shows catch-up in the Playlist Explorer.
- Fixed: the update page shows a target only after a published update, and a failed run no longer moves its time.
- Fixed: a Matchday cache reset whose epoch write failed still drops the automatic matches at the next read.
- Fixed: a Matchday run whose enrichments failed before the budget ended no longer reports all is fine.
- Fixed: a user database in the old storage format with short user rows now gets the merge guard after migration.
- **Manage mapping and template files in the Web UI.** The Mappings and Templates pages create, rename and delete files
  and move a single mapping or template into another or a new file, with a preview of the merge order. The same over the
  API: `POST /api/v1/config/mapping-files/changes` and `POST /api/v1/config/template-files/changes`, and the MCP tools
  `change_mapping_files` and `change_template_files`. All changes of a request are applied together or not at all.
- The figures on the input cards of the update page now say that they count the entries loaded from the provider,
  before any filter of a target, and a question mark explains them.
- The update page shows for each target how many live channels, movies and series the last update published, with
  the time of that update.
- The playlist page has one name everywhere: Playlist Explorer as the page title, Explorer in the menu below Playlist.
- **Publish single channels in a target.** Select channels in the Explorer and publish only these in a target, or add
  them to the groups that the target already has. The bouquet editor lists the chosen channels and shows which ones the
  input no longer has. Also available as `/api/v1/target-bouquets/channels`.
- The bouquet editor no longer overwrites a selection that was changed somewhere else in the meantime. It asks to
  reload before saving.
- Messages in the Web UI are a neutral box with a coloured line at the side instead of a fully coloured one, and stay
  inside the screen on a phone. "Configuration on server changed" stays for 15 seconds, with a line that shows the
  remaining time, and a repeated message starts its time again instead of showing up twice.
- **EPG sources are separate from inputs.** Every guide is defined once in `epg_sources` with a name, and an input only
  links the ones it uses, with priority and logo override. `url: auto` works there too: `input` names the account that
  delivers the guide, and other inputs can use the same guide. Guides that are defined inside inputs move to
  `epg_sources` at the first start. Priorities, comments and `${env:...}` references stay, and the old `source.yml` is
  kept in the backup directory. With `auto_write_config_files: false` nothing is moved and the old form keeps working.
  Versions before this one do not know `input`, so restore the backup before going back.
  In the Source Editor the EPG block has a selection for the input, and an input form only offers EPG blocks.
- Fixed: a saved channel order is no longer ignored when the persist filter removes the duplicate of a channel.
- Fixed: on Windows a playlist file without read permission no longer counts as unchanged.
- Fixed: the catch-up figures of an M3U output count its own channels and numbers instead of those of the Xtream output.
- Fixed: switching deduplicate off and on again in the target form keeps all its settings.
- Fixed: the guide page no longer marks another target after the targets were reordered.
- Fixed: mapping scripts count only the values of a split result toward the 1 MiB text limit, and a limit failure
  inside `for_each` or a block is reported instead of silently dropped.
- Fixed: saving users keeps `${env:VAR}` references of a changed rule when another rule is added or removed, and
  entries with the same value keep their own spelling and position.
- Fixed: a policy-only edit (for example `proxy_by_network`) that lands while users move between `api-proxy.yml` and
  the user database is no longer overwritten with the older state.
- Fixed: a `proxy_by_network` rule with an IPv4-mapped network such as `::ffff:192.168.0.0/112` now matches IPv4
  clients.
- Fixed: when the stored MusicBrainz facts cannot be read, the music index keeps the previous index (with a warning)
  instead of rebuilding albums without year, genre and cover.
- Fixed: a match cache saved under old settings no longer brings back automatic matches after a settings, feed-term or
  alias change cleared them. User corrections stay.
- Fixed: a Matchday provider failure that answers after the run budget counts as a failure, so a run without a success
  no longer reports all is fine. A Bell Media budget stop in the team refresh counts as a budget stop.
- Fixed: a new `proxy_by_network` rule no longer takes over the `${env:VAR}` reference of a changed rule for the same
  network.
- Fixed: users still move to the user database when an `${env:VAR}` reference in `api-proxy.yml` expands to text
  with a `#`, for example in a comment.
- Fixed: after a damaged MusicBrainz facts file all albums that need year, genre or cover are looked up again.
- Fixed: a Matchday cache reset that could not be saved is no longer undone when only the failures are cleared
  afterwards.
- Fixed: after a damaged MusicBrainz facts file the music library is also rebuilt when no album was found again.
- Fixed: the Deezer artwork run no longer drops the cache of albums whose catalog row could not be read.

- **Members of a failover group can stay visible.** With `keep_members` (in `config.yml` or per target, off by default)
  the members also stay in their own playlist group, beside the group channel.
- **Viewers of a shared stream are shown together.** The stream list names the channel once and lists everybody who
  watches it below, each with the own menu.
- **More details at a glance.** The member table of a failover group shows the frame rate, and the size in pixels as a
  tooltip on the resolution. Channels with catch-up carry a clock in the Playlist Explorer.
- Fixed: on a phone the search field of the Playlist Explorer was too narrow to type in, and the log page showed
  every letter of a message in a line of its own.
- Fixed: in the settings of HDHomeRun devices the port field lost the focus while typing, and after removing one of
  several devices with an automatic port the next one showed its values.
- **New look for selections, tabs and the source editor forms.** Option groups are one connected bar and take the full
  width on a phone. Tabs stay on one line and keep their text on small screens; pages with many tabs show them as a
  list at the side. The forms of the source editor are wider, name what is edited, list their pages with text instead
  of icons only, and keep the buttons in view while the fields scroll.
  Blocks of the source editor are neutral cards with a narrow colour marker, wide enough for longer names, and the
  tiles at the side take less room. Every page starts with the same head: the title on one side, its actions on the
  other. A block of several accounts carries a batch badge, outputs are named as such, and the cards of the dashboard
  and the stats page share one even grid. Scrollbars are slim and quiet, and table heads line up with their columns.
- Fixed on phones: the explanation of a field was cut off on both sides.
- **Simpler themes.** Every theme sets the same named colours, and the rest of the interface uses them directly instead of
  through several layers of other names. All palettes stay.
  Tints, badges and hover tones are mixed from the base colours of a theme, so a palette is half as long and its
  small texts are easier to read. Fixed on the way: the GitHub icon was invisible in bright
  themes, and a few places used colours that no theme defined.
- Fixed: the Web UI stopped reacting on the target analytics page when an input had two EPG sources from the same host,
  and in the settings when two HDHomeRun devices got the same port. Only reloading the page helped.
- Buttons that save are blue everywhere, and red is left to buttons that cancel or delete. Names of albums, artists and
  genres in the music pages are plain links.
- The setup wizard shows the right step numbers and translated texts in every step, and no longer reports that table
  settings could not be loaded.
- **Proxy mode by client network.** With `proxy_by_network` a user gets another proxy mode depending on where the
  player is: the first rule whose networks contain the client address wins. Players at home can get redirects, while
  players outside get their streams through the server.
- **Trusted proxies.** The new `reverse_proxy.trusted_proxies` setting lists the networks or addresses of
  reverse proxies in front of Tuliprox. Only their `X-Forwarded-For` and `X-Real-IP` headers count as the
  client address for `network_access`, GeoIP country checks, `proxy_by_network` and the sign-in throttle,
  so a direct client can no longer fake its address with those headers. Without the setting, local
  addresses count as proxies as before. Users with `network_access` behind a proxy with a public address
  (for example Cloudflare) must add that proxy's networks to the list, or their clients are denied by the
  network rules. The same goes for two proxies in a row (for example a Cloudflare tunnel and nginx): list both.
- **Signed redirects.** An input can sign the redirect URLs it hands to redirect-mode viewers
  (`options.redirect_signing` in source.yml) with an HS256 JWT, the nginx `secure_link` MD5
  scheme, or HMAC-SHA256 over path and expiry, so an operator origin or CDN can verify playback
  without the provider credentials. The secret comes from an env reference or a file and stays
  masked in the API. Lists of a signed input never publish the raw provider URL, and a signing
  failure answers `503` instead of an unsigned URL.
- **Mapping test runs in the Web UI.** The mappings page gains a test run panel that previews the edited
  mapping text on the stored playlist of a chosen input, without saving and without asking a provider.
  The result lists the changed fields with old and new values, added channels, matched rules, and
  diagnostics, and marks itself outdated once the text changes. Only one run at a time is allowed; the
  server inspects at most 20000 channels or about 5 seconds and never returns stream addresses or resolved
  environment values.
- Fixed: a mapping test run now finds a mapping whose id is written as `${env:VAR}`, and a stream address a
  script copies into another field no longer appears in the test result.
- Fixed: an explicitly empty genre list in a music override stays empty instead of taking the stored genre,
  and a cover file deleted from disk is fetched again instead of staying announced.
- Fixed: a signed playlist no longer carries the provider catch-up source when the user name is too long for
  the catch-up token; the signed-redirect recipes now send viewers to the origin host.
- Fixed (matchday): games with numeric ids such as `mlbstats-100` no longer share one event, accented feed
  badge terms match, Bell Media keeps the stored games on an unusable answer and ends at the time budget
  like the other providers, and waits from optional requests appear in the report.
- Fixed: the server could stop answering all streams and status requests when a player closed its connection in the
  middle of a request, for example while switching HLS channels. Only a restart helped.
- **Clearer layout in the source editor.** Targets stand in the middle of their inputs and outputs, EPG sources and staged
  inputs count when the lines are untangled, and many independent sources use the width of the page instead of one long
  column. Large configurations are arranged faster.
- **Colours in the mapping and template editors.** Keys, texts, comments, `@fields`, `!templates!`, functions and
  operators are coloured while typing, in the colours of the chosen theme.
- **Tidier Web UI pages.** The Playlist EPG page shows its targets on a phone, marks the chosen one and gives the guide
  more room; **TV Channels** stands above **Overview** in the menu and its fields have help texts; the filters of the
  Metadata Queue stand in one line.
- Fixed: scan directories used only by a `tv_channel` or `music_radio` input were skipped by the library scan, so
  these channels stayed off air without a library input next to them.
- **Sort, favourites and deduplicate in the source editor.** The target form gains a Sort page (rules with
  target, field, order, natural flag, filter and sequence, plus `match_as_ascii`; a plugin `strategy` is shown
  read-only and kept), a Favourites page (cluster, group, filter, `match_as_ascii`), and deduplicate controls
  on the Options page (on/off, `match_by`, `keep`, `match_as_ascii`; a saved plugin keep stays available).
  Filters and sequence entries are checked live, and untouched values save exactly as they were loaded.
- **Matchday gains four keyless providers.** The matchday plugin now also reads Minor League Baseball from MLB Stats,
  the ECHL, the USHL and Canadian junior hockey from HockeyTech, NASCAR race weekends with practice, qualifying and
  race from cf.nascar.com, and the AFL from Squiggle. None of them needs an API key. Bell Media's TSN widget API adds
  the CFL and the CHL, OHL, WHL, QMJHL, AHL and PWHL, also without a key. The league codes are listed in the README of
  the plugin.

- Fixed: Matchday now recognizes home and away feed badges in stream names (such as `(Home)` or `Away Feed`), so
  `feed_separation` splits those feeds into their own labelled channels. Extra badge terms can be configured with
  `home_terms` and `away_terms`.
- **Similar artists, top songs and artist radio.** Music players that speak Subsonic now get similar songs for an
  artist, an album or a song from the library. With `metadata_update.deezer.similar_artists` the server also looks up
  the similar artists and the top songs of every artist in the library at Deezer. No key is needed, only artist names
  are sent, and the switch is off by default. See [Metadata Update](docs/src/configuration/metadata-update.md).
- **Missing years, genres and covers of music albums.** With `metadata_update.musicbrainz.enabled` the server fills what
  the tags leave open from MusicBrainz and the Cover Art Archive. Tags and existing covers are never replaced, the
  files stay untouched, and ratings and play counts stay with their albums. No key is needed, only artist and album
  names are sent, and the switch is off by default.
- Fixed: a broken mapping or template file no longer locks the Web UI. It loads without the content of that file, and
  **Settings > Mappings** and **Settings > Templates** show the error of the file at once.
- Fixed: a cancel right after a failed recording download is no longer ignored until the next retry, and checking a
  template file no longer shows user tokens from environment variables in its error text.
- **Named EPG sources.** A guide that several inputs use is defined once in `epg_sources` of `source.yml` and linked by
  name; priority and logo override stay with each input. The Source Editor shows it as an EPG block that is connected to
  the inputs. Existing sources with an own URL keep working. See
  [Named EPG sources](docs/src/configuration/source.md#named-epg-sources-epg_sources).
- **Scheduled EPG updates.** A schedule with `type: EpgUpdate` downloads the named EPG guides (or all of them) on its
  cron and assigns them from the stored playlists, without asking a provider for a playlist. See
  [Schedules](docs/src/configuration/config.md#4-schedules-schedules). In the schedule form a single target or guide
  can now be picked directly while "All" is selected.
- **Delta updates for playlists.** A player that keeps the Xtream lists in its own database can ask for the changes since
  its last download. With `A-IM: item-delta` and the tag in `If-None-Match` the server answers `226 IM Used` with only
  the added, changed and removed items and the new order, `304` when nothing changed, or the full list when a delta makes
  no sense. It works for live, movie and series lists, survives a restart, and changes nothing for other players. The
  format is open for every client. See [Delta Updates for Playlists](docs/src/player-api-delta.md).
- **Recordings use failover groups.** A live recording of a group channel takes a free slot of another member when
  its planned input is full, and an MPEG-TS recording switches to the next member when its source ends, stalls or is
  too slow, instead of ending early. Limits for recordings and maintenance apply to every member. See
  [Failover Groups](docs/src/configuration/failover-groups.md#recordings).
- Fixed: saving the sources in the Web UI while `source.yml` still had inline templates replaced `template.yml` with
  only those templates. The templates of the file now stay, and `${env:VAR}` references are no longer written out as
  their values.
- Fixed: a recording that was cancelled in the moment it failed was listed as failed or tried again. It is now listed
  as cancelled.
- Fixed: a recording whose input was removed from the configuration went out over the global proxy route. It now fails
  with a clear message instead.
- Fixed: a recording of a channel that was fetched through an alias now uses the proxy and the settings of the input
  that owns the alias.
- Fixed: a live recording whose planned input was removed no longer starts on another failover group member. It fails
  at once, naming the removed input, instead of waiting for a slot.
- Fixed: a changed `mapping_path` or `template_path` in `config.yml` was only read after a restart.
- Fixed: a running HLS session of a failover group kept the old failover settings after a configuration reload.
- Fixed: a radio channel could be released while its encoder was still stopping, so a new listener started a second
  one.
- **Saving api-proxy.yml keeps working for env passwords in block scalars.** Changing such a password or deleting
  its account no longer fails the save; an unchanged reference that fits no YAML style still refuses the save.
- **Parse errors in api-proxy.yml and source.yml no longer quote file content.** They name the file, line and
  column only, so a password next to the error cannot reach the log or the API.
- **Env references in allowed_networks survive a duplicate removal.** A reference whose network normalization drops
  a duplicate stays in the file instead of being replaced by the resolved network.
- **Live sources carry the merged templates after a reload.** Template filters in previews and targets now also see
  templates from template.yml and the mapping files, not only the inline ones of source.yml.
- **A mapping reload that reloads the sources announces both changes.**
- **An unsaved channel order is not lost by choosing another source.** The Playlist Explorer asks first.
- Fixed: after discarding an unsaved channel order in the Playlist Explorer, the source request could carry the
  revision from before another session changed the sources and was rejected. It now uses the current revision.
- **EPG source cache_duration help mentions the two-minute reuse.** With `0`, a download of the same source finished
  within the last two minutes is still reused.
- **Web UI reorder drags find the scroll container once per drag.** The lookup no longer runs on every pointer move.
- **Mapping files can be read and saved over the API.** `GET /api/v1/config/mapping-files` lists the files behind
  `mapping_path` in merge order with raw text, content hash and mapping ids; `PUT` saves one file hash-checked
  (409 on conflict) after validating the complete set in memory, and `POST .../check` validates without writing.
  A changed template also takes effect in the target filters that use it.
- **Template files can be read and saved over the API.** `GET /api/v1/config/template-files` lists the files behind
  `template_path` in merge order with raw text, content hash and template names; `PUT` saves one file hash-checked
  (409 on conflict) and `POST .../check` validates without writing. A save validates target filters, mappings and
  user filters, then reloads the config once. The Web UI edits the files on **Settings > Templates** like the
  Mappings page edits the mapping files: list in merge order with template names, check while typing, save
  hash-checked. See [Templates](docs/src/configuration/template.md#editing-template-files).
- **Mapper syntax errors carry a position.** The shared mapper parser now has a detailed variant that reports the
  line and column in the typed script text when one exists.
- **Mappings page in the Web UI.** **Settings > Mappings** lists the files behind `mapping_path` in merge order
  with their mapping ids and edits one file as raw YAML. While typing, the complete set is checked on the server
  about 800 ms after the last key; errors name line and column (in the script for mapper script errors) and a
  click on a file error moves the cursor there. Saving needs the config write permission and
  never overwrites a file that changed elsewhere. See [Mappings](docs/src/configuration/mappings.md).
- **Playlist lists answer `304 Not Modified` when nothing changed.** The M3U download (`get.php`), the Xtream
  stream and category lists, and the broadcast guide (`xmltv.php`) now carry a weak `ETag` and
  `Cache-Control: private, no-cache`. A client that sends the tag back in `If-None-Match` gets a `304` without a
  body after authentication, instead of downloading the whole list again. The tag is a fingerprint of the files
  the list is built from plus the live configuration, so a playlist update, a guide update, or a changed user,
  password, bouquet, category order, or configuration answers `200` with a new tag. Lists whose content depends
  on the clock or on outside state (live lists with VOD replay, VOD lists with recordings, the Xtream guide view,
  and video or series lists served from the memory cache) keep answering as before without a tag. See
  [Conditional list downloads](docs/src/player-api.md#conditional-list-downloads-etag).
- **Saved channel order per group and target.** The Playlist Explorer API can store the order of the channels of one
  group (`GET`/`PUT /api/v1/playlist/channel_order`, `playlist.read`/`playlist.write`). The order lives in
  `overrides/channel_order/<target>.yml` next to the override files, keyed by parent input, kind and stable override
  id, so provider renames keep their place. It is applied as the last step of sorting, after the group order, in the
  base and the Xtream view alike; unlisted channels keep the order the sort rules produced. Saving keeps entries of
  channels that are missing from the current playlist behind the entry they followed before, a concurrent change
  answers `409`, duplicate entries `422`, and an unreadable file is logged and ignored for one update instead of
  failing it. In the Playlist Explorer, **Sort channels** opens the reorder view of the selected live group of a
  target: drag and drop single or multiple selected channels, move to the top, the bottom or a position from the
  row menu or the selection toolbar, reset the saved order, and a note naming how many channels cannot be saved
  because their id is missing or duplicated. See
  [Playlist Item Overrides](docs/src/configuration/playlist-overrides.md#125-group-order) and
  [source.yml sort](docs/src/configuration/source.md#325-sort).

- **Provider expiry in the account info of a user.** With `exp_date_from_inputs: true` on a user, players show the
  earliest expiry of the inputs behind the user's target. The date never extends the user's own `exp_date`. The switch
  is also in the user form of the Web UI. See
  [Expiry from inputs](docs/src/configuration/api-proxy.md#expiry-from-inputs-exp_date_from_inputs).

- **Per-user M3U category order.** The category order tab of the Web UI bouquet editor has an Xtream/M3U switch. The
  M3U order (provider, A-Z, Z-A, or drag and drop) sorts the groups of the user's M3U playlist, whatever type their
  items have. The HDHomeRun lineup keeps the provider order.

- **Own cache duration per EPG source.** `cache_duration` on an entry of `epg.sources` (for example `12h` or `2d`) sets
  how long its downloaded file is reused, so a guide can be loaded less often than the playlist. Without a value the
  `cache_duration` of the input applies. The value can be set in the EPG source editor of the Web UI.

- **Rename rules and mapping picker in the target form.** The source editor target form gains a Rename
  page: rules can be added, edited, deleted and reordered as a table, are checked while typing, and can
  be previewed on sample text. The mapping page now picks IDs from the loaded mappings in order and keeps
  unknown IDs visible. See [source.md](docs/src/configuration/source.md).

- **Music user state memory.** Per-user Subsonic state now unloads after five idle minutes (a sweep checks every
  60 seconds, flushing changed records first, and the next access reloads from disk), playlists store one header
  record plus one record per entry so edits and disk listings touch only headers and changed entries, the disk
  listing cache holds at most 256 user files, and per-user caps are now 200 playlists of 5000 entries, 50000
  starred items, ratings and play stats, a 5000-entry queue, 1000 bookmarks and 1500 recent plays. See
  [Music API](docs/src/configuration/music-api.md).

- **Maintenance refusals are recognisable in the log and in the stream history.** Each refused
  playback writes one info log line with user and channel; credentials in it are masked while
  `sanitize_sensitive_info` is on. The stream history records these answers as `maintenance_rejected` instead of
  `connect_failed`, shows them as "Maintenance mode" in the Web UI history table (also findable through the
  event search), and QoS aggregation and provider statistics no longer count them as provider failures.
  Older history files stay readable. Catch-up of a failover group skips members in maintenance. See
  [Stream History](docs/src/configuration/reverse-proxy.md#7-stream-history-stream_history).

- Movies and series without a genre now get it from TMDB when `resolve_tmdb` is on.
- **Catch-up loss funnel on the playlist statistics page.** Each target now shows where catch-up is lost while
  the target is built: how many live channels with catch-up remain after the filters and after the mappings,
  how many are published, and the losses by stage (filter, mapping, duplicate, bouquet, hidden override,
  persist filter), split into channels that were removed and channels that stayed but lost their catch-up.
  A mapping that removes catch-up on purpose is shown as information, not as an error. Failover group
  members folded into one published channel count as merged, not lost. A per-output table reports carried,
  dropped, and not-supported status (HDHomeRun and STRM do not carry catch-up), and the affected channels
  download as CSV. The channel list is capped at 500 rows; the page and the CSV mark the cut.
- **Catch-up section on the playlist statistics page.** Each target shows how many live channels offer archive
  playback, how far back the archives go (depth buckets, average, median, longest), the distribution by catch-up
  type and input, per-group counts, and how many catch-up channels have no EPG, with a CSV export of those
  channels. The All Targets table gains a catch-up column. Catch-up counting now follows the published archive
  rule, so M3U catch-up and timeshift channels count and channels switched off by mapping do not.

- **Client session header.** Clients can send `X-TP-Session-Id` with an id generated once per app start. The id is
  the master session identity and stays stable across IP and user-agent changes, while the classic fingerprint
  remains the fallback for header-less requests; non-IP `X-Real-IP` or `X-Forwarded-For` values are ignored. See
  [Sessions, HLS, Catchup and Reconnects](docs/src/configuration/connection-handling-sessions-and-reconnects.md).
- **Option to turn off automatic config file writes.** With `auto_write_config_files: false` in `config.yml` (switch in
  the main config of the Web UI) only explicit saves change config files. Migrations and provider account states then
  apply in memory. For inputs with a `panel_api` accounts and their reported states are always saved. See
  [config.yml](docs/src/configuration/config.md#automatic-config-file-writes).
- **`shared_burst_secs` per input and for failover groups.** `options.shared_burst_secs` on an input and
  `shared_burst_secs` in the failover group settings (global or per target) override
  `reverse_proxy.stream.shared_burst_secs`. A new viewer of a running shared stream then starts further behind live
  only where the provider delivers in bursts, and a member switch aims for the same delay. A fresh start is unchanged.
  See [Shared Live Streams](docs/src/configuration/reverse-proxy.md#shared-live-streams).
- `api-proxy.yml` is no longer rewritten on every load. Comments, key order and quoting stay as written.
- Moving users between `api-proxy.yml` and the user database no longer replaces `${env:VAR}` references in the file with
  their values.
- Creating, changing, moving or deleting a user, and saving the api-proxy config in the Web UI, no longer replace
  `${env:VAR}` references in `api-proxy.yml` with their values.
- With `use_user_db`, saving the api-proxy config in the Web UI no longer writes the accounts of the user database to
  `api-proxy.yml`.
- Starting another channel or seeking right after closing a catch-up stream no longer waits for the old slot. When the
  same player starts a new playback, a closed catch-up that was delivered as one body (not HLS) gives up its user
  connection and its provider slot at once.
- Saving failover groups answers at once while a playlist update of the target is running. A new member order or policy
  then takes effect as soon as the update is finished. Groups with dynamic member rules can still need a playlist
  update, see [Hot reload](docs/src/configuration/failover-groups.md#hot-reload). The group editor redraws less when a
  large file is edited.
- The country flag of active streams no longer stays missing after a browser refresh.
- The save button of the failover groups explains which changes apply at once and which need a playlist update.

- **Subsonic step in the setup wizard.** The first-run setup wizard gains a **Subsonic** step directly after
  the **Library** step, with the same fields as the Subsonic config page. Per-user scrobbling tokens and the
  failover group, panel, and job settings stay out of the wizard. See
  [Music API](docs/src/configuration/music-api.md).

- **Metadata queue view.** The web UI shows the live metadata queue with statistics,
  filters, and delete, ignore, and pause actions. Pause controls are reachable without a
  selection, and unchecked rows in select-all mode are excluded from bulk actions. See
  [Metadata update](docs/src/configuration/metadata-update.md).

- **24/7 TV channels are available.** A `tv_channel` input turns matching local library entries into
  continuous live channels with a schedule, served as HLS or MPEG-TS. See
  [TV Channels](docs/src/configuration/tv-channels.md).
- The music index needs less memory. Embedded lyrics and rarely used tags (sort title, MusicBrainz ids, ISRC,
  ReplayGain, BPM, comment) are read from disk when a client asks for them. The view of a target shares unchanged
  albums, artists and folders with the index and unloads after five idle minutes.
- Idle TV channels release their schedule and video facts after five minutes and resume the stored schedule.
- Idle TV catalog snapshots now expire after their TTL, and idle radio stations release their playout and
  runtime after the idle stop; the next watch or listen reloads them.
- **Shared and failover group live starts are instant again.** A fresh shared MPEG-TS stream and the first member of
  a failover group now start at the first keyframe at once, without holding the provider start-up burst back; the
  player buffers the burst. Member switches inside a running group keep the live edge trim, so the delay behind live
  stays bounded. `reverse_proxy.stream.shared_burst_secs` now only sets the join depth for a new viewer of an
  already running shared stream and the alignment target for member switches inside a running failover group.
- TS TV viewers start further behind the live edge, so playback no longer stalls between encoder chunks.
- The per-user connection limit now counts TV viewers correctly, and eviction can replace a TV viewer
  to free a slot.
- Failover group members now show resolution, codec, and bitrate from stored probe data when no
  runtime probe is available.
- **Failover group editor.** Member and rule row actions gain *Move to last place*. Members with catch-up now
  show a clock icon at their title.
- Dashboard active failover streams now show the group channel title; the active source still names
  the playing member.
- Paused failover group members can be re-enabled from the member table row actions.
- Saving a new member order of a failover group changes stream selection at once, without a playlist update;
  the published channel entry updates with the next playlist update.

- An interrupted first music override save no longer leaves a populated marker without a store file.
- An unreadable music stamp reset file no longer keeps live override stamps from clearing.
- Hidden playlist candidates keep the channel number from the view before the persist filter runs.
- Explorer override lookups ignore empty entries, matching the server: an empty alias entry no longer shadows the parent entry.
- Undoing a bulk edit after a lost save response now settles when the server already holds the undo result.
- **Stream history filter.** `reverse_proxy.stream_history.filter` limits which streams are written to the stream
  history, and so counted in the QoS numbers and shown in the history view. It uses the usual filter syntax,
  templates included; plugin calls are refused. Leave it empty to record everything, as before. A stream keeps
  the answer from its connect, so its disconnect is written exactly when its connect was.
- **Filter for stored positions.** `web_player.progress_filter` limits for which movies, series and recordings the
  watch progress is stored, for example `Group ~ "Movies"`. Leave it empty to store every position, as before.
- **Volume slider and a menu in the live player.** The volume slider is wider and is there on phones too. On a small
  picture the bar keeps pause, stop, mute, the slider, the previous and next channel and full screen. The programme
  guide, the source, the sound track, the subtitles, picture in picture and the shortcuts are in the menu with the three
  dots. A browser that does not let a page set the volume (Safari on an iPhone) shows only the mute button.

## 3.4.0 (2026-12-20)

- **Per-cluster reverse proxy stream buffer.** `reverse_proxy.stream.buffer` gains a `clusters` list
  (`live`, `vod`, `series`; catch-up counts as VOD). With `clusters: [live]`, only live streams allocate the
  RAM ring buffer; VOD, series, and catch-up streams are piped directly with no ring buffer, which saves RAM
  because clients buffer and seek those themselves. Shared live streams use the configured buffer size only
  when live is selected. When `clusters` is absent, every cluster is buffered exactly as before.
  Movie and series HLS resources follow their source cluster, timeshift archive playback counts as VOD
  on every route, and the Web UI stores an explicitly empty `clusters: []` selection instead of
  resetting it to all clusters.

- **Emby and Jellyfin movie and series backdrops and season covers in Xtream output.** Movies now publish their
  server backdrops in `info.backdrop_path` in server order through the resource proxy, and a matched catalogue
  airing in `xmltv.php` lists the same images as `<image type="backdrop">`; a movie without backdrops publishes
  an empty list and no backdrop element. Series publish the show backdrops in both `get_series` and
  `get_series_info` (an empty list when the show has none, never the poster, also for shows without a
  year or seasons), and each season carries its own
  primary image as `cover` and `cover_big`, left unset when the season has none. Episode artwork is unchanged.
  All image URLs stay on the Tuliprox resource proxy, so no media server credentials reach clients.

- **Shared live streams start 10 s behind live by default.** `reverse_proxy.stream.shared_burst_secs` now
  defaults to `10` instead of `3`. With 3 s, streams whose data arrives in bursts with gaps of several seconds
  (for example through a VPN) ran the player buffer empty and kept buffering. Set the value explicitly to keep
  the previous delay.

- **Explorer, library scan, and hidden-item fixes.** A bulk-tool save that finishes after a
  source reload no longer leaves every Apply button disabled; the rewrite dialog waits for its
  per-item provenance before applying; toggling off the last selected item clears the shift
  anchor; discarding orphan overrides no longer toasts success when a file was skipped; a
  playlist whose source and managed items are all hidden publishes as intentionally empty
  (duplicate lines sharing one id count per line); the video classification fingerprint
  advances after a video-only scan of an auto directory; and an explicit album-artists list
  wins over the scalar album-artist tag for the primary album credit.

- **Internet radio stations play the music library as live streams.** A new `music_radio` input defines
  stations in `source.yml`, each with a name, optional logo and filter over the scanned music catalog,
  walk order (`sequential`, `shuffle`, or `random`), format (`mp3` or `aac`), bitrate (default 192
  kbit/s), and idle behavior (`on_demand`, `pause_on_idle`, or `keep_running`). Every station appears
  as a live channel in M3U, Xtream Codes, and HDHomeRun outputs and plays continuously: listeners who
  join late hear the current track, with ICY metadata for clients that send `Icy-MetaData: 1`. The
  Subsonic `getInternetRadioStations` endpoint and `GET /api/v1/me/music/radio` list the stations of the
  caller's target (both lists need a `subsonic` output on the target), and station encoders share the
  library `max_radio_transcodes` limit (default 4) plus the usual per-user connection limits. `HEAD`
  probes answer with headers only and never start a station or take a slot. Format and bitrate changes
  apply at the next track boundary; a format change ends existing listener responses there because
  their content type changes. The music Web UI shows a Radio shelf on Home and a Radio page; playing a
  station uses a live player mode with a Live badge and a now-playing title that refreshes every
  15 seconds. See [Radio Stations](docs/src/configuration/radio.md).

- **Music targets take an explicit `subsonic` output.** A new `subsonic` target output marks the target
  for the music APIs: Subsonic `/rest`, the Web UI music API, `capabilities.music`, and both radio
  lists serve a target's music only when the target carries the output next to a `music_library` or
  `music_radio` input. The catalog is built with the output even without a `subsonic:` block in
  `config.yml`; the `subsonic.enabled` switch (still `false` by default) gates `/rest` for client apps
  only, while the Web UI music tab, `/api/v1/me/music/*`, media routes, and radio keep working without
  it. The config rejects a `subsonic` output without a music input, a second `subsonic` output on one
  target, and IPTV outputs on targets that read only `music_library` inputs (plugin outputs stay
  unrestricted; a `music_radio`-only target may carry IPTV outputs next to `subsonic`, because stations
  are live channels there too), so a music-only target needs no dummy playlist output. Existing music
  targets need a `subsonic` output added before their music shows again. The admin playlist explorer
  shows a music target's catalog (read-only music view for music-only targets, Playlist and Music tabs
  for mixed targets) over the admin music API under `/api/v1/admin/music/{target}/*`, and the source
  editor offers output blocks by media kind and warns on mismatched outputs.

- **Admins can edit music track metadata.** In the playlist explorer's music view, web users with the
  `library.write` permission correct track fields (title, artist, album artist, album, genres, year,
  track and disc) and upload a custom cover per track or for a whole selection, including renumbering
  by file name. A bulk cover upload stores one shared file for every track; oversized uploads answer
  `413 cover_too_large`, and an id field past 5000 ids answers `400 too_many_ids`. Edits are stored as
  overrides inside Tuliprox - the files stay untouched, a rescan keeps them, and they win over tags and
  derived names everywhere, target filters and station filters included. Reading the edit state needs
  `library.read`; proxy users and Subsonic credentials cannot write. Overrides of removed files are
  pruned after 30 days.

- **Music names from files, patterns, and generated covers.** Music tracks without tags derive artist,
  album, and title from folder and file names, including single-folder layouts: a stem starting with
  the folder name makes the folder the artist, `_-_` / ` - ` / en-dash separators split artist and
  title, underscores read as spaces, and CamelCase folder names split into words for display. A scan
  directory can set `name_pattern` (tokens `{artist}`, `{album}`, `{albumartist}`, `{year}`, `{track}`,
  `{disc}`, `{title}`, `{ignore}`) to replace the heuristics for its files; invalid patterns fail
  config load with an exact error. Tags always win over every derived value. Albums, artists, and
  tracks without artwork show a generated cover in the Web UI instead of an empty tile.

- **Optional Deezer artwork lookup and folder resolution.** With `metadata_update.deezer.enabled: true`,
  a background job fills missing album and artist images from the public Deezer API after library
  scans: strict artist and title matching only, rate-limited (default 5 per second, clamped to 1 to
  10), images cached below the metadata cache path (at most 2 MiB each), misses retried after
  `cache_days` (default 30). The same job decides once per folder whether a single folder whose files
  carry no artist hint is the artist or the album: sampled tracks vote with the same strict matching,
  a majority folder-as-artist match sets that artist (each track's album comes from its own hit),
  otherwise an album search can supply the album artist, and below both thresholds nothing changes.
  Image downloads are fetched only over https from `dzcdn.net` or a subdomain of it; every other URL
  is refused before any request is sent. Embedded and folder art always wins, decisions are cached per
  folder and recomputed when the folder's files change or a miss expires, and scan directories with a
  `name_pattern` are never resolved. Downloaded covers serve the Web UI and Subsonic `getCoverArt` and
  artist info. Only artist, title, and album strings are sent. The dashboard credits dialog notes the
  Deezer artwork lookup while it is enabled.

- **Playlist Explorer bulk tools: numbering, rewriting, EPG matching, and hiding.** The bulk edit panel
  gains sequential channel numbering in the current sort order (start, step, skip used numbers, with a
  preview), regex/prefix/suffix name and title rewrites with before/after preview (re-verified on the
  server), EPG auto-match proposals from the target smart matcher, and hide/show for a selection via a
  new `hidden` override field that leaves every output (M3U, Xtream, HDHomeRun, STRM) while staying
  listed in the Explorer with a badge and a filter toggle. Target Explorer requests (`?explorer=true`)
  merge target-hidden items with their override identities, so hidden items stay visible and unhideable
  from the target view. Selection gains shift-click ranges, select-all-in-group, and one-level undo of
  the last bulk operation. All changes are ordinary per-item overrides (`playlist.write`). Hidden-item
  resolves are cached per target and cluster and invalidated by override or input changes.

- **Unified hardware-capable Docker image (`linuxserver/ffmpeg:version-9.0-cli`).** The separate
  `scratch` and `alpine` runtime images are replaced by one unified image
  (`ghcr.io/euzu/tuliprox:latest`, based on `linuxserver/ffmpeg:version-9.0-cli`) so hardware
  transcoding (`vaapi`, `qsv`, `nvenc`) works alongside `libx264`; the legacy
  `ghcr.io/euzu/tuliprox-alpine` tag stays published as an alias of the same image. The image builds
  for `amd64` and `arm64` (`armv7` uses the release binaries, macOS builds from source) and starts the
  app under `tini`, which reaps orphaned `ffmpeg` processes. GPU passthrough and CPU sizing are
  documented in [Installation](docs/src/installation.md).

- **Signed number fields in the Web UI.** Signed priority fields in the editors accept a leading minus
  while typing, so negative values can be entered directly.

- **Connection grace counts the granted slot.** A grace admission now counts the connection kind its
  capacity decision grants (normal when a normal slot is free, otherwise the soft slot) and decides
  under the user's currently stored limits, so held viewers cannot activate past the normal-plus-soft
  total and a stale grace timer cannot rewrite a live user's limits.

- **Web UI music tab and player.** API users with `capabilities.music` get a Music tab next to the
  Playlist tab in the playlist explorer. The music tab browses home, albums, artists, songs, and
  playlists over the JSON API under `/api/v1/me/music/*` (paged lists) and plays through the Web
  player: reorderable play queue persisted per user, now-playing view with synced lyrics, seek,
  shuffle, and a previously played history on Home. A public Spotify playlist or album imports into
  the user's playlists (`POST /api/v1/me/music/import/spotify`), creating or updating the destination
  playlist. Web playback appears in Subsonic `getNowPlaying` for other users of the same catalog,
  under the Web player's own client name (`tuliprox-web`).

- **Music user state and scrobbling.** Stars, ratings, play counts, playlists, play queues,
  bookmarks, and play history live in one B+Tree database per account (`subsonic/users/` under the
  storage directory), keyed by a stable generated `music_id` that survives renames and updates;
  flushes are durable, so state survives restarts. One Subsonic `scrobble` call carries at most 500
  track ids. Web scrobbles count only with live playback evidence, answer `{ "recorded": true }` for
  a stored play (resubmitting the same playback id does not count or forward twice), and keep a
  bounded history of the 1500 plays with the newest playback times. ListenBrainz and Last.fm
  forwarding stays optional per user.

- **Library scans, directories, and classification.** Scan directories carry names; `library` and
  `music_library` inputs select directories with `directories: [...]` (empty means every enabled
  directory, unknown names fail validation). Scans respect the per-directory `recursive` flag,
  classify by `content_type` (`auto`, `movie`, `series`, `recording`, `music`), reclassify a
  directory once after its `content_type` changes, and retire rows of a kind the directory excludes.
  A failed directory listing keeps the catalog entries below it; only files a successful listing
  shows as absent are removed. Video and audio files are cataloged through the separate
  `supported_vod_extensions` and `supported_audio_extensions` lists, which must not overlap.

- **Music Web player now-playing sharing, browser Forward, and playlist edit fixes.** The Web player now reports
  under its own fixed client name (`tuliprox-web`), separate from REST clients by report origin, even a REST
  client that uses the same name, so neither replaces the other's now-playing row. The music documentation now states that Web playback appears in
  `getNowPlaying` for the other users of the same catalog, like every Subsonic client. Browser Forward restores the
  detail page it lands on, a playlist deletion that finishes after the user picked another route keeps that route,
  playlist page stars reconcile only for rows the loader installs, a removal no longer applies to rows of another
  catalog view, updated track lists always rerender, a disposed player ignores late async completions, a seek
  preview never publishes or saves its previewed position, and lyric auto-scroll no longer treats its own smooth or
  clamped scroll as a manual one. Lyric following now centers the active line in the lyrics box, pausing during a
  seek drag saves the real playhead, Previous on the first track publishes the restored position, and a section or
  breadcrumb reset binds its root to the current browser entry so one Back returns there.

- **Music web player fixes: drag reorder, sign-out teardown, and resilient queue and playlist editing.** Dragging a
  queue row now reorders it again, the browser and in-app back buttons leave detail pages reliably, and signing
  out or switching users stops playback and clears the media session instead of leaving the old track sounding.
  The Spotify import rate-limit countdown ticks down again, ending the queue resets the stream and playback
  state for a fresh play, a seek preview clears when a drag ends on its start value, and removing the last
  playing track stops the tick and clears the media session. Lyrics follow late answers and auto-scroll without
  treating its own scroll as a manual one, playlist rename, visibility and remove edits wait for their own
  operation and reload when a newer page landed meanwhile, playlist stars share the page star state, the queue
  list stops jumping when older pages load, and long lists append new pages without recloning the loaded rows.

- **Bounded scrobble batches and full artist sources.** One Subsonic `scrobble` call now carries at most 500
  track ids and a larger batch answers a generic error without counting any play; accepted batches append
  their plays and sort the history once. An artist source in play, shuffle, queue append and playlist append
  now queues the artist top tracks first and then the remaining visible tracks of the artist albums in album
  order, so an unplayed artist queues its tracks instead of answering 404.

- **Bounded creation sync chain, generation-tagged pending syncs, and epoch-bound credential flushes.** A
  music database creation now syncs only the containing directories of the configured storage directory,
  `subsonic`, `users` and the database itself; ancestors above the storage directory are the operator's
  provisioned path and never sync, and a denied sync of the storage directory's entry in its parent warns
  once and continues instead of failing every flush. Each pending chain sync carries an obligation
  generation, so a retry clears only the flag generation it started with and never a newer publication's.
  A Last.fm disconnect and a ListenBrainz token change now bind their flush to the account epoch that
  committed the change: when the account was removed and re-added under the same music id before the
  flush, the answer is HTTP 409 instead of certifying the successor entry. The music documentation now
  distinguishes a failed token replacement, which keeps the new token active in memory, from a failed
  clear or disconnect, which leaves forwarding off in this process.

- **One full-chain directory sync rule for music databases, a flush-before-answer disconnect, and a
  shutdown flush that ignores retired writers.** A database creation now syncs the containing directory of
  every path component from the filesystem root down to `users` and the database itself, whether the
  directories already existed or the creation made them; a failed sync stays pending per database and every
  acknowledging flush retries the whole chain until it succeeds. A Last.fm disconnect and a ListenBrainz
  token change now answer only after the change is flushed to disk, and answer an error when the flush
  fails, so a disconnected credential cannot come back after a restart. The shutdown flush starts the
  configured accounts directly and waits only for their writers, so a blocked writer of a retired account
  no longer delays it. A flush retries a pending chain sync under the write gate even when the database
  cannot be loaded, and deleting an account whose users directory is already gone clears the pending flag.
  The music documentation now requires a consistent backup (source stopped, or an
  atomic snapshot of database and logs together) and states that the now-playing current-row check runs
  when a note is queued, not when the provider worker sends it, so a note superseded or expired while
  queued can still be sent, as with a Subsonic REST report.

- **Music state creation syncs the storage directory chain, the shutdown flush retries pending syncs of
  restored accounts, and account deletion keeps an unconfirmed pending sync.** The
  shutdown flush retries pending directory syncs for a configured account that was restored under the
  same music id even when no music request loaded it again, while retired accounts stay excluded.
  Deleting an account clears the pending chain flag only after the database is confirmed
  gone. The music documentation now states that a database-only restore is safe only when the source
  had no pending write-ahead log at backup time.

- **Full directory chain sync on creation, pending syncs kept at store level, and hard-link publication
  cleanup.** Every first flush now syncs the containing directories of `subsonic`, `users` and the database,
  whether the directories already existed or the flush created them; on Windows the sync is a no-op and the
  write-through move carries the durability instead. A failed sync stays pending per database at store
  level, kept across account reloads, and the next acknowledging flush
  retries it before counting the state as written. On the hard-link publication fallback, a failed removal of
  the staging name now only logs instead of failing the publication. Restoring a music database now documents
  the write-ahead log as part of the set: restore the database with its `.wal`, or move stale logs aside,
  while tuliprox is stopped.

- **No partial database at the final name, fresh-install directory syncs, and retried publication syncs.**
  A first flush now moves its complete staging file onto the final name in one no-replace operation
  (write-through on Windows) instead of copying into that name, syncs the containing directories of the
  database chain, and keeps a failed directory sync pending: the next
  flush retries it before acknowledging the state, even when no record changed.

- **Durable first flush, live state wins over a restored database, and media session clear on an empty
  queue.** Publication now syncs the parent directory after the final database name exists and refuses to
  publish beside a destination write-ahead log; playback refresh spends only the report budget and takes
  no admission claim. In the player, a refetch that leaves no current track now clears the browser media
  session (`none`, no metadata) instead of leaving the vanished track shown as playing.

- **Exact Web play claim tokens, staged database creation, and player recovery stops.** Admission now
  returns the claim token it took and the submitting request moves that exact token into its guard, so a
  request that builds its guard only after a successor reclaimed the same track and playback id can no
  longer release the successor's live claim. A first flush builds the complete state in a staging file and
  publishes it without replacing an existing database. Live in-memory state wins: a database that appears
  at the path while the flush runs is reconciled to the live state, so records present only in that file
  are removed; stop tuliprox before restoring files under `subsonic/users/`. A failed staging write
  removes only its staging artifacts. In the player, a due position save now recovers when either
  version slot is missing, a pending seek revalidates the track as well as the entry before sending, and
  a source recovery that leaves an empty queue stops playback and notifies subscribers instead of letting
  the lost track keep sounding.

- **Exact Web play claims, exclusive state creation, and player rollback recovery.** A retiring Web
  request now settles only the claim token it acquired, so it can no longer free a successor claim that
  reuses the same account key, track and playback id after the account was removed and re-added; two
  submissions of one play can no longer both count. State flushes keep the disk baseline unknown when a
  retry reload fails (the next flush reconciles in full instead of writing only the pending edit onto an
  older database), and a creation batch claims its database exclusively at dispatch: when a database
  already exists by then, the flush re-diffs against it instead of resurrecting a removed record. In the
  player, a position write acknowledgment from before a version reset no longer overwrites the recovered
  versions, a due position save with missing versions and no running reader now requests version recovery
  instead of rearming forever, and a source play whose acknowledged write the server lost (for example a
  restart before the flush) reconciles the saved queue as recovery at its saved position instead of
  autoplaying the older track from zero as the lost source. Rollback recovery also compares track ids,
  so a recovered queue showing another track at the same entry reloads it.

- **Web scrobble receipts stay inside their account incarnation, Spotify destination source checked before
  fetching, state flush baselines, bounded queue rollback, and artist ranking snapshots.** The Web receipt
  lookup now reads through the same epoch fence as every other account-state read, so a request captured
  before an account was removed and re-added under the same music id no longer answers `recorded: true`
  for the recreated account. A Spotify save naming an existing playlist with another or no source answers
  `import_destination_mismatch` before any fetch instead of a fetch failure masking it as `502`. State
  flushes carry the baseline with the write plan: only a complete-state batch may create a database, a
  diff against an existing database requires it (also after the retry read), and the write gate stays held
  through reconciliation and retry with a retirement recheck, so a deleted account is never recreated.
  In the player, repeated queue pages from an older structural revision reconcile around the current
  entry after one deferral instead of replaying scroll reads, and a queue-version generation captured at
  read start gates every missing-version fill, so conflict recovery can no longer be undone by a late
  restore. Artist pages carry a `top_tracks_revision` token over the whole ranking; top-track paging
  restarts when it changes, even at a steady total, while albums page independently. The receipt
  guarantee now states that the track must stay visible, provider forwarding is best-effort across a
  restart, and pause recovery depends on a successful refresh and submission.

- **Web player queue reconciliation, now playing on resume, and Spotify re-import reload.** A queue page older
  than the acknowledged position version now gets one fresh read, then the client recovers to the server page
  instead of re-reading the same page forever after a restart. Pressing Play or Resume publishes now playing for
  the current track again, so a resume after the now-playing row expired shows the track; scrobble retries still
  refresh silently. A late queue-restore answer only fills a missing server version or revision and never
  replaces one a read or write already established. On the artist page, a discarded top-track page no longer
  reconciles star states. In the Spotify import dialog, a failed destination Reload now says so and keeps Reload
  available, and Preview stays blocked until Reload succeeds, after which a fresh preview is required before
  saving.

- **Web scrobble receipts only match Web-recorded plays, minted playback ids never repeat after a restart,
  and a vanished state database is rewritten in full.** Each recorded play now stores whether the Web adapter
  recorded it, so an id a Subsonic REST caller supplies can no longer satisfy the Web receipt for the same
  account and track; REST reports still count and forward as before. Server-minted playback ids are fresh
  random ids, so the first unnamed report after a restart cannot repeat the id of a play recorded before it,
  and an overlong submitted id counts as unnamed at admission, so it can submit on the live now-playing
  evidence. A Spotify save whose named destination is already absent answers `import_destination_mismatch`
  before fetching, instead of a fetch failure masking it. State flushes check for a lost database before
  skipping an up-to-date write and open incremental batches against the existing database only, reconciling
  against disk when the file vanished mid-flush, so an explicit flush recreates a removed database in full
  while a new account without state still creates none. Two documented limits of the retry receipt: the
  history keeps the 1500 plays with the newest playback times, so an older-timestamped submission can leave
  the window at once, and an acknowledgement can land before its scheduled flush, so a stop in between loses
  the history record and a retry after the restart can count the play again.

- **Scrobble retries dedup on the recorded play, evidence refresh never publishes now playing, and a
  missing state database rewrites in full.** The Web playback id lands with the recorded play, so a
  resubmission naming it answers `{ "recorded": true }` without counting again - also after the live
  evidence expired, was evicted, or the server restarted, for as long as the play sits in the bounded
  history; `{ "recorded": false }` now reads as "this submission stored nothing", since a concurrent
  submission may still record the play. `POST /api/v1/me/music/playback/refresh` renews one attempt's
  evidence for retained retries without publishing now playing, a live playback id stays bound to its
  track, and a dropped submission handler releases its claim so the retry can count. Flushes hold the
  per-user write gate until the dispatched blocking write returns and rewrite the complete state when a
  previously persisted database is missing instead of losing every unnamed record. The per-user
  scrobbling control shows whenever music is usable (Web or REST), account-state Io failures answer
  `500 internal_error` on the Web routes, and a Spotify import with an unknown destination id answers
  `import_destination_mismatch` with or without a sent revision.

- **Web scrobble retries cannot count twice, Spotify saves bind to the destination they first saw, and
  playlist pages count only the playlists they can still serve.** A Web playback attempt is consumed by its
  first recorded play and stays in the bounded per-user map until it expires: resubmitting its playback id
  answers `{ "recorded": true }` without counting the play again or forwarding a second provider report, so
  a retry after a lost response is safe. A Spotify save binds to the destination state observed before
  fetching (one playlist id at one revision, or no playlist for the source) and the commit compares it under
  the lock - it creates only while the source is still absent and replaces only while the same playlist
  still carries the bound revision, otherwise it answers `409 playlist_superseded` and stores nothing.
  Playlist listings recheck eligibility per owner before slicing, so `total` and the returned page describe
  the same list instead of a short page under a stale total. The Web UI player sends every scrobble attempt
  and queue write through one sender per playback and one queue writer, retries a failed playlist restart
  from offset zero, and a Spotify re-import save sends the revision its preview was bound to.

- **The Web UI player batches queue edits, pages album, artist and playlist lists, and keeps its lists bounded.**
  Album tracks, artist top tracks and albums, and the playlists list now load in pages on scroll instead of
  one capped read, and every infinite list appends into the buffer it already holds instead of recloning all
  loaded rows per page. Independent queue edits ride one ops batch, the position tick runs only while playing
  or starting playback, and the next-track preload compares ids instead of cloning track rows. Long listens
  refresh their playback evidence before the server window closes, so a track without a catalog duration still
  scrobbles; a paused track whose duration arrives publishes it at once, so the seek control wakes up. The
  queue panel keeps the viewport row in place when its loaded window slides, starting playback from an empty
  queue no longer trips the development hook check, and a playlist rename or visibility change whose answer
  carries a newer catalog view reloads the loaded tracks before any removal can bind to shifted rows.

- **Scrobble answers say whether the play landed, queue conflicts carry the position version, Spotify
  re-imports respect intervening playlist edits, and playlist listings summarize only the page.** The Web
  scrobble route answers `{ "recorded": true }` for a stored play and `{ "recorded": false }` for a
  submission that stored nothing, so the player retries it without repeating a recorded play. Queue conflict
  answers carry the stored `position_version`, so a tab that outlived a restart adopts the server version
  instead of failing every later write. A Spotify re-import can send the destination playlist revision read
  before fetching and answers `409 playlist_superseded` when the playlist changed meanwhile; when the
  request sends no revision, the server snapshots it before fetching, so an edit landing while the import
  runs answers the same 409 instead of being overwritten, and the re-import dialog sends the revision its
  page holds and shows a reload hint on that answer. Playlist
  listings collect headers first and compute each visible count, duration and cover only for the requested
  page. Two Subsonic fixes ride along: a replaced play queue deletes the records of the entries it dropped,
  so they do not reappear after a restart, and album lists with `size=0` answer no albums.

- **The Web player adopts the server position version after a conflict, retries dropped scrobbles, and
  keeps its batches and lists honest under concurrent edits.** A conflicting write forgets the in-memory
  revision and version, so the recovery page adopts the server values even when a restart lost an
  acknowledged save; edits that write the current entry wait behind this client's own position save and
  for a known version, independent appends never share a batch that the position check can reject, and a
  source append always sends alone. A dropped scrobble refreshes its playback evidence and retries within
  a bounded budget, kept alive after the track ends, and evidence age counts from dispatch. Pausing during
  a source play still loads the accepted track, paused. Artist top tracks restart when the ranking moved
  (albums keep paging), a delayed playlist rename never replaces a newer header, and the playlist lists
  restart from zero when their total moves between pages instead of marking a shifted list complete.

- **Music list reads reuse cached catalog orders and carry playlist counts with their headers, album and
  artist details page their sections, guest credits reach an artist's top tracks, and playlist listings
  recheck the owner at page time.** Album name, artist, year and newest orders, genre name and count orders,
  and the frequent and recent album lists are built once per catalog view (the user lists now score from the
  play, star and rating records instead of scanning every album), and album pages pass their offset and limit
  into the catalog instead of sorting the whole list per page. Playlist listings compute each playlist's
  visible count, duration and cover in the same read as its header, recheck a loaded owner's public flag,
  revision and existence when the page item is built (a playlist that turned private or was deleted drops
  out instead of answering from a stale header or a disk copy), and answer `?own=true` with only the
  caller's playlists for pickers such as the add-to-playlist dialog. `GET /me/music/albums/{id}` pages its
  tracks with `offset`/`limit` plus `tracks_total`, and `GET /me/music/artists/{id}` pages its albums with
  `albums_offset`/`albums_limit` (default 500) plus `albums_total` and `top_tracks_total`; cover tokens
  mint once per cover per request. An artist's top tracks and artist queue or playlist sources now count
  every visible track that credits the artist, including guest credits on another artist's album. Queue
  pages and playlist details walk their entries once, collecting only the answered page. Spotify import
  matching no longer rejects fuzzy title pairs that share no trigram. The music API docs spell out that an
  exhausted now-playing report budget answers `{}` with no registered attempt, that empty or over-128
  character playback ids are replaced by a server-minted id (scrobble with the returned id), and that
  positional playlist edits must send both read revisions because `view_revision` is checked only when sent.

- **Queue batches that move the current track bind to the position version, Web scrobbles wait for their
  playback registration, and music state writes move less data.** `POST /me/music/queue/ops` now requires the
  current `position_version` on every batch that writes the current entry or position (`set_current`, `play`,
  `play_source`, `clear`, and edits removing the current entry) and grows it on acceptance, so a delayed batch
  can no longer overwrite a newer saved position; a missing or stale version answers
  `409 { "error": "position_superseded" }` and stores nothing. The player tracks whether the server confirmed
  its playback attempt, registers again before the first qualifying scrobble when it has not, and only counts
  the track scrobbled after the submission lands, so a delayed or failed now-playing report no longer loses
  the play. Server-minted playback ids skip ids a client already holds, a cancelled flush keeps its pending
  record keys for the next write, queue edits record only the order keys they touched, disk listings share
  one parsed state per dormant user instead of cloning it per request, and playlist create and edits no
  longer clone whole playlists or states to answer.

- **The Web UI player renders position once per second, the queue panel slides its browse window, and playlist
  pages restart on a catalog change.** Position events now fire only while playing when the displayed second
  changes (driven by the audio `timeupdate` with the tick as backup), so a paused player bar and now playing
  view no longer re-render four times a second. Created queue ids map through one index pass instead of a scan
  per id, appended queue pages join the window without recloning loaded rows, the panel browse range slides
  over three pages instead of widening without bound, and the queue list renders only the rows under the
  viewport plus overscan. Infinite scroll loads a page only while its marker actually intersects the viewport.
  On the playlist page, paging binds both the playlist revision and the catalog `view_revision` and restarts
  from offset zero when either moves, a successful track removal applies the ops header locally instead of
  reloading every loaded page, a failed prefix reload blocks ordinary paging until its retry lands (and shows
  its retry even on an empty playlist), and the add-to-playlist dialog keeps Add disabled after a conflict
  whose list refresh failed until a refresh retry delivers a current revision. A queue read that reconciles
  around the current entry now keeps a track clicked while it ran when that entry is still loaded, and a panel
  scroll deferred behind a queue write resumes in its own direction at a fresh offset.

- **Music requests read only the page they answer, playlist creation answers the header only, and Web plays bind
  to one playback attempt.** Browse, playlist and queue reads project their pages out of the stored state
  instead of cloning it per request, song title and artist orders and the recent-album order cache once per
  catalog view, and Spotify matching runs off the request executor against a cached catalog index. Creating a
  playlist now answers 201 with its header only; its tracks load through the detail page like an ops answer.
  Playlist headers carry the catalog `view_revision`, and a positional edit (`remove_at`, `move`) that sends a
  stale one answers `409 { "error": "playlist_superseded" }`, because a catalog change shifts visible
  positions without changing the playlist revision. Every Web play start now carries a playback id from its
  now-playing report to its scrobble submission, so two tabs of one account keep separate evidence (at most
  eight live attempts per user), and resuming after a pause refreshes the same attempt before the qualifying
  submission instead of losing the count to an expired note.

- **Music state flushes write only the records a commit touched, a write-ahead log without its database fails
  instead of loading empty, and a now-playing report superseded before enqueue is dropped.** Commits now track
  the record keys they change, so a queue position save writes one meta record instead of comparing whole user
  states on every flush. A missing main database with a pending write-ahead log answers as an error and stays
  unloaded until the log clears, instead of starting empty beside committed work. A now-playing report that a
  newer report from the same client replaced while it waited for the scrobble connection load is dropped instead
  of forwarding out of order. Once queued, a now-playing note is not checked again before the provider sends
  it, so a note superseded or expired while queued can still be sent, as with a Subsonic REST report.

- **The queue panel browses past the playback window without losing its place.** The player keeps a playback
  window around the current track and a separate browse range for the queue panel: scrolling the panel loads
  further pages and keeps those rows loaded even while playback stays near the current track. Queue rows now
  key by their server entry id, so another client inserting a track cannot lend one row another row's place,
  and a replaced queue drops every stale row. Add to Queue past the loaded tail, a reload after Play Album,
  and a position save made before its entry is known all reach the server instead of applying to a loaded
  page that stops early. Clear Upcoming enables whenever tracks follow the current one on the server, loaded
  or not, and a drag to the first loaded row does nothing while unloaded entries sit before it.

- **Queue batches are bounded, Web play reports need playback evidence, and stale player reads never
  overwrite fresh edits.** A queue or playlist ops batch carries at most 64 edits, and one queue batch
  retains at most twice the queue limit in expanded source ids (identical sources share one expansion);
  past either bound the batch answers `400 { "error": "limit" }` and stores nothing, while a remove or
  clear earlier in the batch still frees room for a later append. A Web UI scrobble submission counts
  only after a now-playing report of the same user for that track inside its duration plus slack, and
  every user admits at most 60 Web play reports per minute; a dropped report answers ok and forwards
  nothing to the providers. A music state database whose write-ahead log cannot be replayed now fails
  its request untouched instead of being quarantined, and the playlist page and the player queue window
  restart or defer reads that arrive across an edit instead of mixing two revisions.

- **Playlist edits bind to the read revision, queue positions carry their own version, and the music state
  files stay owner-only.** Every playlist now carries an edit `revision`; a `POST /playlists/{id}/ops` batch
  that sends a stale one answers `409 { "error": "playlist_superseded" }` and applies nothing, so a stale tab
  reloads instead of removing the wrong track. The playlist detail answer moved to the list envelope
  (header fields plus `total` and streamed `items`, in JSON or CBOR), `POST /playlists` accepts an optional
  `source` expanded in the same request, an over-cap `append_source` answers `400 { "error": "limit" }`
  instead of truncating, and `play_source` validates `start_index` against the capped list. Queue position
  writes send and bump a `position_version` (returned by queue pages and ops answers) and answer
  `409 { "error": "position_superseded" }` for a delayed older save; source appends truncate against the
  working queue while their batch applies. A music state file that fails to open for I/O reasons (for
  example permissions) now fails the request and is retried untouched instead of being quarantined as
  corrupt, an ambiguous flush error re-reads the database before the next diff, the first now-playing report
  after a restart loads the scrobble connections before admission, short submissions never enter the Last.fm
  queue, and the users directory, databases and WAL files are owner-only from creation.

- **All B+Tree databases are created owner-only.** Database, temporary and WAL files written by the storage
  layer (playlists, EPG, music state and the rest) are created with mode `0600` on Unix. Directory access
  alone does not let another user read a `0600` file: tools that read the storage directory as another user
  must run as the file owner, or the operator must grant file access (for example through ACLs).

- **Playlist edits and whole-list queue plays travel as operations and sources, not track lists.** Playlist
  changes now go through `POST /api/v1/me/music/playlists/{id}/ops` as one atomic batch (`rename`, `set_public`,
  `set_comment`, `append`, `append_source`, `remove_at`, `move`): positions count the visible entries, hidden
  entries stay stored, a rejected batch changes nothing, and the answer carries the playlist header only. The
  full-list playlist PUT and the tracks append route are gone; Subsonic `updatePlaylist` keeps its protocol
  replace semantics. Queue `play_source` and `append_source` name a playlist, album, artist or genre and the
  server expands the visible tracks capped at the 5000-entry queue limit, optionally shuffled by seed, so
  play, shuffle and add-to-queue of whole lists send no track list and the player refetches only the page
  around the new current entry. Add-to-playlist from an album or artist sends a source the same way.

- **Playlist detail pages by default, issued media URLs follow the Player API switch, and queued scrobbles
  stay bound to their connection.** `GET /api/v1/me/music/playlists/{id}` without a `limit` now answers the
  default page of 50 tracks, and the Web UI playlist page loads further pages on scroll (play, shuffle and track
  removal fetch the whole list first). Redeeming a stream or cover URL rechecks the effective Player API access,
  so disabling it stops already issued URLs with 403. A queued ListenBrainz or Last.fm job captures the connection
  generation at enqueue and drops instead of sending when the token or session was replaced, disconnected or
  cleared in between; plays for a disabled or unconnected service no longer fill the provider queues. A rejected
  playlist edit now keeps the old name and public flag, and a bound Spotify re-save no longer fails on the
  submitted name it never uses (an unknown destination answers 409).

- **Music list answers stream as JSON or CBOR, and queue tail edits reach the whole queue.** The Web UI music list
  routes (home, albums, album, artists, artist, songs, genres, genre, playlists, playlist detail, search and the
  queue page) now stream their answers through the shared serialization helpers and answer CBOR on
  `Accept: application/cbor`, which the Web UI requests for these routes; both shapes decode to the same DTOs.
  `GET /api/v1/me/music/playlists/{id}` gained `offset`/`limit` paging for its tracks (without a `limit` it
  answers the default page). The queue ops gained `remove_after` and `shuffle_after`, which act on every entry
  after the named one server side, hidden entries included, so clear-upcoming and shuffle no longer stop at the
  loaded player window. The player prefetches the next queue page when the current entry nears the window edge and
  fetches around the current entry when a move runs past the window, instead of stalling at its edge.

- **Web UI queue edits are operations on stable entries, with paged streamed reads.** The saved play queue now
  carries a per-user entry id and an order key per entry plus a revision that grows on every content change, and
  a flush writes only the entries an edit touched. `GET /api/v1/me/music/queue` answers one visible page
  (default limit 100, maximum 500, `around=current` for the page holding the current entry) streamed as JSON or
  CBOR, `PUT /api/v1/me/music/queue/position` saves the position only while its revision matches, and
  `POST /api/v1/me/music/queue/ops` applies append, insert, remove, move, clear, play and set-current edits
  atomically and answers the new revision with the created entry ids. The old full-list queue save and its
  per-mount stamp are gone. The Subsonic play queue routes keep their full replace and full list semantics; a
  replace assigns fresh entry ids and bumps the revision. The web player keeps a window of entries around the
  current track, loads more pages on scroll, and refetches that window when a write is superseded.

- **Music user state now lives in a B+Tree file per user.** Stars, ratings, play counts, playlists, the play queue,
  bookmarks, recent plays and the scrobbling connections are stored as individual records in
  `<storage_dir>/subsonic/users/<hash>.db` instead of one JSON file per user, and a flush writes only the records
  that changed. The music API is unreleased, so older JSON state files are ignored and not migrated.

- **Queue saves keep hidden entries, re-imports update the opened playlist, and star overlays follow the
  fetch they raced.** A Web UI queue save now keeps stored entries the user's target cannot see (behind their
  nearest surviving visible neighbour, like a playlist update) instead of dropping them whenever the visible
  list is saved again, and the stored current entry keeps its slot; Subsonic `savePlayQueue` keeps its explicit
  replace semantics. A re-import from a playlist page binds the save to that playlist (`destination_playlist_id`,
  409 `import_destination_mismatch` when it is missing, foreign, or carries another source), shows the link
  read-only, and reports "updated" only when the answer names that playlist; editing the import link after a
  preview clears the preview and Save sends the previewed link. Star reconciliation now runs at each accepted
  response with only that page's items, keeps overlays of writes that raced the fetch, and accepts server values
  for older writes.

- **Star toggles, seeks, queue restore, and queue saves stay in order under overlap and timeouts.** One star
  write per item runs at a time and a failed toggle returns to the last confirmed state, so rapid clicking can
  no longer resurrect an unconfirmed star. A seek made before the stream metadata arrives now waits for it
  (the newest target wins) instead of being dropped, and a direct seek leaves no stale target behind. The
  saved-queue restore runs under the same deadline as queue saves and compares every retry against the queue
  revision it started from, so a stalled restore retries on schedule and never overwrites an edit made while
  it loaded. Queue saves carry a per-mount stamp with an increasing sequence; the server remembers the last
  accepted sequence of up to eight mounts and rejects a stale save from the same mount with
  `409 queue_superseded`, also when another mount saved in between, so a save that timed out in the browser
  cannot overwrite a newer one. Unstamped saves keep the previous behavior and leave the remembered sequences
  untouched. Star surfaces on one page (star column, row menu, cards, detail heroes) now share one star state,
  so a write started in one place blocks the others and a confirmed star shows as Unstar everywhere; fresh
  page data replaces a confirmed value another client has since changed.

- **Music star toggles, the songs page, and the player recover from failed or out-of-order updates.** A failed
  star toggle restores the state from before that toggle, a slow older star answer no longer overwrites a newer
  toggle of the same track, the songs sort indicator now follows the loaded sort across page loads, and Next on
  the songs page retries a page whose load failed. In the player, a stream that fails again after its one
  automatic remint stops at the last position so Play mints a fresh URL, seeks during a pending stream load
  apply to the new stream, every queue-limit rejection shows its own notice, a failed queue restore retries
  instead of leaving an empty queue, browser shortcuts stay untouched while no track is loaded or a modifier
  chord is pressed, and a stalled queue save no longer blocks later saves. Transcoded seeks now send the same
  fractional offset the player shows.

- **The music player and browse pages discard stale answers instead of applying them.** A slow album or artist
  request no longer replaces a queue the user has since started, a sort or page change no longer shows the previous
  page under the new numbers (and Songs retry reloads the selected page), and detail pages ignore answers for a
  route that is no longer selected. In the player, switching tracks stops the old audio at once, a pause pressed
  during stream recovery stays paused, a rejected browser play request shows Play again, a failed stream request
  can be retried with Play, queue writes run one at a time in edit order, removing the current track resets its
  position, and the saved queue never restores over edits made while it loaded. Star toggles stay in their confirmed
  state, Space activates the focused button instead of toggling playback, queue edits stop at the 5000-entry server
  limit with a notice, scrobbles count heard time rather than track position, and transcoded seeks keep showing the
  position inside the track.

- **Spotify import and the music media API keep their data and keys straight.** An imported track now counts as
  found only when a listed artist matches the catalog artist (or the source lists no artist), mixed-script titles
  stay distinct, an embed page without a track list answers `schema_changed` instead of clearing a playlist, and
  the truncation warning counts the raw embed rows. Stream and cover URLs keep a configured `web_ui.path` prefix,
  media tokens stop working when the account moves to a new music key, stream answers keep the Subsonic cache
  policy, recent plays order by play time, and removing a visible playlist track keeps the entries the user
  cannot currently see.

- **The music UI uses the shared components for its sections and buttons.** The found and missing lists in the
  Spotify import dialog now sit in collapsible panels that start expanded, and the player bar cover and the
  now playing tabs render through the shared image button component. Titles, content and look stay the same.

- **A public Spotify playlist or album can be imported into the music library.** `POST /api/v1/me/music/import/spotify`
  reads the track list of the pasted link from its public embed page (no Spotify account needed, one fetch per import),
  matches every track against the user's own target catalog, and answers the found tracks with their source position
  plus the missing ones. A preview saves nothing; a save writes a normal playlist (albums too) that stores the canonical
  `source_url`, and importing the same link again replaces its entries while keeping id, name and public flag. Imports
  are limited to one per 10 seconds and 20 per hour per user (429 with `retry_after_secs`); bad links answer 400 and
  fetch or schema failures answer 502. Embed pages list at most 100 tracks, reported through `truncated`. The Web UI
  Playlists page imports through a dialog with a preview (found and missing tracks, the missing list copyable to the
  clipboard) and a save step; a playlist page with a stored source link offers Re-import, which pre-fills the dialog
  and updates the same playlist.

- **The Web UI music player has a now playing view with lyrics and a reorderable queue.** The cover or the expand
  button in the player bar opens a drawer with the large cover, artist and album links, shared transport and seek
  controls, and tabs for the track summary, lyrics, up next and technical info. Synced lyrics highlight and
  auto-scroll with the playback position (pausing auto-scroll for four seconds after a manual scroll) and seek on
  click; the queue reorders by dragging or Alt+Arrow keys, rows can be removed, and upcoming tracks can be cleared.
  The dominant cover color accents the drawer and the album and artist heroes. The random album sort now keeps one
  seeded shuffle across pages, a songs double-click queues the following songs across pages, and the browser back
  button leaves music detail pages.

- **The Web UI music tab is the full browse UI.** The placeholder rows give way to a sub-navigation (left column
  on wide screens, scrollable chip row on narrow ones) over Home, Search, Albums, Artists, Songs, Genres and
  Playlists, with album, artist, genre and playlist detail pages inside the tab behind a back button and
  breadcrumbs. Home shows quick picks and forgotten favourites as horizontally paged song grids, listen again
  and recently added as large album cards, and genres as chips, with empty states for no music yet and no
  history yet. Albums and artists load in infinite pages of 100 behind lazy-covered cards (albums with a
  name, artist, year, recent, frequent and random sort), songs use the shared paged track table with server
  sorts and double-click play, and search debounces 250 ms behind a stale-response guard with Enter playing the
  first hit. Every row and card carries the track action menu (play, play next, queue, add to playlist or a new
  playlist, optimistic star with rollback toast, go to album and artist); album pages group tracks by disc and
  artist pages lead with top tracks; playlist pages show the cover mosaic and, for the owner, rename, public
  toggle, confirmed delete and track removal. The shared table component gains a double-click row callback.

- **The Web UI music tab has a player shell.** API users with `capabilities.music` get a Playlist and Music tab
  switch above which the player engine runs, so playback continues across tabs. The sticky player bar shows
  cover, title, transport controls, seek and volume sliders, a star toggle and the queue panel; the Music tab
  lists the home shelves as plain rows that play, queue next and add to the queue until the browse pages land.
  Playback preloads the next track, falls back to mp3 transcoding with `time_offset` seeking when the browser
  cannot play a format, re-mints an expired stream URL once, restores the saved queue paused, syncs queue
  changes debounced, reports now-playing and scrobbles after half of a track, and answers keyboard shortcuts
  and Media Session actions.

- **Queue restore downloads no catalog, and dragging the seek slider seeks on release.**
  `GET /api/v1/me/music/queue` now answers the visible tracks in queue order with the current index remapped
  onto them (a current on a since-removed track falls back to the next visible track at position zero), so
  the player restores the saved queue from that single answer instead of paging the whole song list. Dragging
  the seek slider only moves the displayed position and seeks when released, which keeps transcoded playback
  from reloading the stream on every drag step; repeated Left and Right presses within 400 ms add up into one
  seek.

- **The Web UI music API can play media and change user data.** New bound-token routes bring playback and covers to
  the browser: `GET /api/v1/me/music/tracks/{id}/stream-url` mints a stream URL for the track duration plus
  1800 seconds (clamped to 3600 to 14400 seconds), and the JWT-free `/api/v1/music/stream/{id}` and
  `/api/v1/music/cover/{id}` routes verify the token against the user music key, recheck the account and target
  visibility, then serve ranges, ffmpeg transcoding and scaled covers like the Subsonic endpoints. Cover tokens
  use 15-minute buckets and stay valid when the UI replaces the `size` parameter; track, album, artist and
  playlist DTOs now carry a `cover_url` at size 300. Media URLs also carry `s`, a public handle of the token
  subject (the first 32 hex chars of the blake3 hash of the music key), so the media routes resolve the account
  in one lookup and verify the token once instead of trying every account; a missing, malformed or unknown
  handle answers 401, and a recreated account's new handle retires its old URLs. Write routes cover stars,
  ratings, playlist create, rename,
  append and delete (owner only), the play queue shared with Subsonic clients, and now-playing and scrobble
  reports through the same per-user state path as `/rest`.

- **The Web UI can browse music over a JSON API.** New read-only routes under `/api/v1/me/music/*` (home, albums,
  artists, songs, genres, playlists, search, lyrics) serve the user's target catalog with the same visibility
  rules as the Subsonic API, behind the API user JWT. `capabilities.music` reports availability; a user without a
  music id or without a target catalog gets `false` and 404 on the music routes. The home route aggregates quick
  picks, listen again, forgotten favourites, recently added albums and top genres from the recorded play history.
  The Web UI pages follow in later steps.

- **Music play history is kept for the upcoming Web UI home.** Counted plays now also record a bounded
  recent-plays history next to the play count; there is no user-visible endpoint for it yet.

- **Music user state is keyed by a stable per-account `music_id`, assigned at startup.** Accounts created through
  the API or the Web UI always get a generated id (a request id is ignored), updates keep the stored id or assign
  one when the account has none yet, and at startup every account without one gets a generated id filled into the
  store that owns it (`api-proxy.yml` or the user DB) after user DB recovery and the store merge, without touching
  any other field or row and without moving any state file. When both stores hold the same account, an existing id
  from either side wins. An account that still has no id (a failed persist, or hand-written config added at reload)
  has no music state access until the next startup or an API save assigns one; the music API answers not authorized
  and logs the account name, while IPTV access is unaffected; reloads assign no missing music ids and move no music
  state files, though they may still write other config files (for example a migrated `plans.yml`). Rewritten config
  files (for example `api-proxy.yml` at startup) are replaced atomically and keep the permissions of the file they replace; a new file is owner-only (0600
  on unix). State
  files are never
  swept automatically: a removed account's id-keyed file stays on disk unreachable behind its random id, and only an
  explicit API delete removes the state file and sidecars after in-flight writes drained (best effort, so a
  successful delete does not guarantee the file is gone, and skipped while another account still carries the same
  id). Two accounts that share one `music_id` still publish at startup but lose their music access until fixed;
  saves and reloads reject duplicates. A username starting with `music:` is just a username. The former
  `accepted_users.json` registry and its cleanup markers are gone: the store syncs the configured accounts at
  startup and after every reload, create, update and delete, and listings only show configured accounts under their
  current username.

- **Failed sources saves and mixed-kind scans keep live and catalog state exact.** A config hot reload now takes
  the same save lock as a sources save, so a reload cannot publish a newer library between a save's scan-root
  sync and its rollback. A rollback restores the previous live scan roots before the file restore and rebuilds
  the music index over them, also when the file restore fails. A processing or delete failure keeps the
  fingerprint pending of every directory covering the failed path that either catalogs the failed kind or
  still holds the unresolved old row (for a series row, every directory covering any of its stored episode
  paths), and an unreadable folder cover or lyrics
  candidate no longer blocks the other sidecar's update.

- **Shared-path scans and music folder ids stay per directory and per user.** A
  music directory node inside overlapping folders keeps its id when another folder gains its first track, so a
  saved folder id keeps working. A scan directory that no enabled input selects keeps its pending classification
  fingerprint without sending a completed sibling's unchanged files through metadata resolution on every scan,
  and a processing failure only keeps the fingerprint of directories that reach the failed file pending, so a
  non-recursive sibling on the same path can still complete. An unreadable lyrics candidate keeps its stored
  path for its own track even when a sibling track read the folder first.

- **Music streams, catalog views and playlist reads keep the served snapshot exact.** A transcoded stream now
  hands the checked track file itself to ffmpeg on stdin, so a file swapped in during the admission waits can
  no longer redirect the transcode to a fifo or another file, and seeking for a time offset keeps working.
  A music view build that mixes an older index with a newer target catalog now serves the loaded catalog
  instead of a cached view that is newer only on the index side, and every request reads its index and view
  from one snapshot. `getPlaylists` answers not authorized when the account is deleted while the call runs,
  instead of returning the deleted account's playlists.

- **Persisted scan roots stay prepared on a sources save with hot reload off.** A sources save that syncs scan
  directories from a persisted `config.yml` with hot reload off now prepares relative roots against the persisted
  storage directory resolved with the startup home/default rules, restores the previous live roots when the save
  rolls back (so a retry
  syncs and rebuilds again), and rebuilds the music index after the successful reload when the sync changed the
  roots, so newly enabled roots serve their tracks without waiting for another rebuild. The duplicate music
  password error now names the user that newly joins the group instead of an existing member.

- **Library scans keep shared-path directories, overlapping music folders and sidecars exact.** Two scan
  directories on one path now track their classification fingerprints per directory name, so disabling one
  directory and changing its `content_type` no longer reprocesses the unchanged files of its enabled sibling on
  every scan, while the disabled directory keeps its pending reclassification for when it is enabled again.
  Overlapping music folders keep separate directory nodes per folder tree, so a non-recursive folder inside a
  recursive one no longer lists the nested subfolder, and paths used by one folder keep their existing ids. A
  stored folder cover is retired when a clean lookup finds no folder cover, even when the scan root moved below
  the folder the cover came from; embedded covers stay untouched. A folder-cover or lyrics candidate that
  cannot be checked (for example a followed symlink whose target returns an error) now fails that listing and
  keeps the stored sidecar metadata instead of clearing it, and sidecar discovery takes the same equally deep
  scan directory as serving.

- **Last.fm connect popups and ListenBrainz token clearing keep per-click ownership exact.** A second connect
  click now closes the first popup instead of orphaning it, and a stale connect completion closes only its own
  popup, so the active popup still hands off to Last.fm. The handed-off popup drops its opener link before it
  navigates to Last.fm. A ListenBrainz token typed after a save or clear click is no longer cleared by that
  request's completion. The music docs now state that the Last.fm callback stores the session, that each
  scrobble queue holds 1000 jobs, that Last.fm skips tracks of 30 seconds or shorter, and that
  `transcodeOffset` appears only when transcoding is enabled.

- **Music account recreation, api-proxy reloads and scrobble retries keep per-user state exact.** A disk listing scan that races deleting and
  recreating a music account no longer lands in the listing cache or serves the earlier account's playlists under the recreated name. An api-proxy
  hot reload now clears the state of an added user before publishing the config and retires removed users after it, so a newly added account cannot
  read a same-named earlier account's stars, playlists or tokens, and a write made right after publication cannot be wiped by the reload. Reads and
  updates that race a retirement now fail as retired instead of landing on the retired entry, calls for a retired name no longer leave an unloaded
  entry behind, and a pending-delete retry finishes only the delete generation it started, never a newer failed retirement or creation. A late music
  view build for an older index or catalog no longer replaces the newer cached view or stamps stale data as the newest revision. `POST
  /api/v1/config/main` now resolves `${env:...}` references in an incoming scan directory name and path before it checks the persisted inputs, and
  `GET /api/v1/config` returns `library_directories` with web auth disabled as well as with `SourceRead`. Each scrobble provider now caps its retry
  queue at the channel capacity and drops further retries with a rate-limited warning, so a failing provider can no longer grow the retry heap
  without bound.

- **Last.fm credentials, duplicate music passwords, sequential config saves and music catalog caching stay exact.**
  `GET /api/v1/config` now masks a literal `subsonic.scrobbling.lastfm` key and secret and keeps `${env:...}`
  references visible as written, so a config save can no longer copy a resolved secret into `config.yml` or
  overwrite the stored credential with the mask; `POST /api/v1/config/main` accepts the documented env
  references (it validates a resolved copy and writes the references unchanged). Repairing a duplicate music
  password group of three or more users works again: moving or deleting one member publishes, while a user who
  newly joins a duplicate group is still rejected. Saving `source.yml` after a scan directory was added to
  `config.yml` with hot reload off no longer rolls the sources save back: the live scan directories first
  take the persisted state. A music catalog read that races a target run no longer caches the new ids under
  the missing-file stamp, so a later fail-closed removal serves an empty catalog instead of stale tracks.

- **Subsonic album lists, starred lists, callbacks and stream telemetry keep visible-track values exact.**
  The `frequent`, `recent`, `starred` and `highest` album lists now break score ties with the sort name of the
  album as rebuilt from the visible tracks, so a hidden track sort tag no longer orders a restricted album.
  `getStarred` and `getStarred2` with a `musicFolderId` now also keep starred track-only artists (for example a
  guest artist on a compilation) whose visible tracks in that folder credit them, matching search. Behind
  several proxies the Last.fm callback now takes the first `X-Forwarded-Host` and `X-Forwarded-Proto` entry
  instead of the whole comma-joined value, so the redirect keeps the client-facing host and scheme. Subsonic
  audio streams register as local audio in the active-stream telemetry and stream history. The music API docs
  now state the cover art `Cache-Control: private, no-cache` the server sends.

- **Subsonic read endpoints fence the authenticated account incarnation and keep private annotations private.**
  A request that authenticated before an account was deleted and recreated under the same username now answers
  not authorized (error 50) on the read endpoints as well, instead of serving the recreated account's playlists,
  bookmarks, play queue, stars or ratings; `getPlaylists` also fails when the caller's own state file cannot be
  read instead of silently omitting the caller's playlists. `getNowPlaying` entries now carry the requesting
  user's own stars, ratings and play counts, never the playing user's. A playlist listing never serves a cached
  disk copy of an owner whose state loaded in memory since that copy was scanned, so a playlist made private or
  deleted in memory stays hidden. A custom rejection video served because a user's connections are exhausted
  keeps its video content type, cache control and body on `stream` and `download`, instead of being saved as the
  requested audio file. `setRating` for a playlist id checks the playlist inside the same write as the rating.
  A track file replaced by a directory or a fifo now answers like an unknown id on `stream` and `download` and
  never blocks or reaches ffmpeg, matching `HEAD`.

- **Library scans keep disc-named roots, shared paths, and sidecar rules exact.** A scan directory named like
  a disc folder (for example `disk1`) no longer resolves album folders and folder covers above the directory,
  so two such directories no longer share one embedded-cover entry. A movie rebuilt from a stored music or
  series row no longer carries that row's thumbnail, scan directories that share one path now track
  classification changes of every directory on the path, a failed listing in a non-recursive directory no
  longer freezes a healthy nested directory below it, and folder-cover and lyrics sidecars count only regular
  files under the deciding directory's symlink rule. Music search and album lists with a visible-track set and
  a folder filter now match albums and artists by their visible tracks in that folder only.

- **Library inputs and the music index respect the `recursive` flag of a scan directory.** A non-recursive
  directory now emits and indexes only the files directly inside it, instead of every file below it, so a
  nested directory selected by another input or disabled in the config no longer leaks into this input, a
  target, or the `MusicIndex`. The `library` input also ignores `recording` directories, and a stale series
  row now leaves when one episode was deleted and the remaining episodes were reclassified into movie or
  music rows. A manual library rescan additionally aborts the target rebuild when the main config changed
  during the scan, and a cancelled music index rebuild no longer blocks later rebuilds.

- **Library scans keep removals exact after failed listings, deferred series, and non-UTF-8 aliases.** A failed
  `recording` scan directory no longer freezes an ordinary directory on the same path, so deleted ordinary
  files still prune while the recording failure still counts as a scan error. A deferred series group whose
  stored episode vanished from a consumed, unfrozen directory, or is now discovered only as a track or movie
  instead of a series episode, now counts as a scan error, so a manual rescan
  does not rebuild targets from a stale episode. The non-UTF-8 skipped count survives a failed root listing,
  a non-UTF-8 directory symlink no longer blocks its representable target directory and no longer counts as a
  skipped file, and a manual library
  rescan aborts the target rebuild when the sources changed during the scan. The local library docs state
  that a clean scan after a freeze applies removals only for rows that are no longer protected.

- **Library scan retention, series deferral, and non-UTF-8 file handling stay deterministic.** Ordinary catalog
  retention and classification fingerprints now count only `auto`, `movie`, `series`, and `music` scan
  directories, so an enabled `recording` (DVR) directory on a shared path keeps DVR discovery active without
  deleting cached rows from a disabled or unconsumed ordinary directory. Series reconciliation plans connected
  components of scanned series groups and their stored owner rows before any write, deferring the entire
  component regardless of group order whenever any involved owner or group is protected, and counts deferred
  series groups holding new or changed episodes as scan errors so manual target rebuilds do not run on an
  incomplete catalog. Media files whose path is not valid UTF-8 are skipped during discovery with one lossy
  warning per file and counted in `files_skipped` instead of storing lossy paths, and the local library docs
  clarify that a clean scan after a frozen-directory kind change retires the old row only once the old kind is
  no longer protected.

- **Library scans preserve protected rows across frozen roots, series merges, and DVR directories.** Below a
  frozen scan directory (failed listing), a readable file that changed kind now writes under a fresh id and
  keeps the stored row of the old kind until the next clean scan retires it, while same-kind updates still
  continue in place. Merging stored series rows defers when any owner row is protected by an unconsumed kind or
  a frozen directory, preventing duplicate series rows for the same episode until a scan consumes all involved
  kinds. `recording` (DVR) directories stay separate from `auto`, `movie`, `series`, and `music` root winner
  selection so an overlapping DVR directory no longer hides ordinary library items, and the local library docs
  describe overlapping-directory protection and failure exceptions explicitly.

- **Library scans retire rows of a kind the directory excludes.** A directory `content_type` of `music`, `movie`,
  `series`, or `recording` now retires stored rows of the excluded kind in the next scan: a replacement row
  continues under the same id, a stale row without a replacement is removed, and the directory fingerprint can
  complete. Only a kind the `content_type` allows but no enabled input consumes stays protected beside its
  replacement, as before.

- **Library scans keep unconsumed rows and count every failed removal.** A failed removal of a superseded
  catalog row counts as a scan error in every scan mode, so the standalone library scan task reports it and
  the next scan retries it. Scan consumption follows the directory `content_type` everywhere: a `music`
  directory never counts as covering video and a `movie`, `series`, or `recording` directory never counts as
  covering music, so a scan that builds one kind keeps the stored rows of the other kind beside their
  replacements instead of deleting them. Overlapping scan directories now catalog a file once per path as
  reached, so a symlink and its target under different directories keep both entries; the same path reached
  through several directories still resolves to the innermost directory, with the first configured directory
  winning at equal depth. Cleaning up orphaned catalog rows reports an unreadable row inside an existing
  catalog instead of reading it as an empty catalog.

- **Library scan coverage and thumbnail cleanup follow the scanned files exactly.** A thumbnail stays when any
  remaining catalog row cannot be read after a row delete. When a file changes kind between the video and audio
  lists while the old kind stays unconsumed, the replacement row writes under a new id and the old row stays
  until a scan consumes both kinds again. Scan consumption coverage follows reachability, so a non-recursive
  directory no longer counts as covering files in its subdirectories. Overlapping scan directories discover each
  file once, from the deepest directory. The local library docs state that a sources save keeps an `${env:...}`
  directory placeholder only when the request contains it, and that the Web UI source editor currently sends
  resolved names.

- **Library scans and config saves stay exact after a reclassification.** A sources save now resolves `${env:...}`
  references in the incoming `directories` selection before validating it (the saved file keeps the placeholder), so
  a selection that names a configured directory through an env variable is accepted. In a library scan, a file path
  that a retained series row and a track or movie row share now continues the row of the kind the scan builds,
  instead of writing a new row on every scan; a series row whose episodes all became tracks leaves only when video
  is consumed for its directory in that scan, so a music-only scan keeps it until a video consumer runs. Deleting a
  catalog row reports only unlink failures: when the deleted row has thumbnail references the scan keeps them if
  the reference listing fails, and skips the listing when it has none.

- **Library scans reclassify a directory once after a classification change and freeze it after a failed listing.**
  Each scan directory stores a fingerprint of the extension lists and its `content_type`; when the fingerprint
  changes, the next scan re-derives every file of that directory under the current lists instead of dropping its
  catalog entries first, and later scans are incremental again. A stale row leaves only after its replacement
  row was written, a row whose re-derivation fails stays, and the new fingerprint is stored only after a
  complete scan of every media kind the directory involves, so an unconsumed kind, a frozen directory or a
  processing error retries on the next scan. A directory with any failed listing in a scan reports an error and stays
  completely unchanged for that scan (new files and changed movie or track files still write); the next clean
  scan applies the removals. A failed-publication mark of a music catalog now clears inside the replacement
  commit that publishes the catalog, while the publication guards are held, instead of after it.

- **Catalog storage failures keep the previous state instead of reading as empty.** A catalog delete propagates
  every failure except a missing file, a failed listing of the catalog directory is an error for the music index
  rebuild, the library scan and the thumbnail sweep (unreadable single entries in a listed directory still skip
  with a log line), and a music catalog read done while a failed-publication mark stood is served uncached
  instead of being stored as a clean empty set. The parse-only directory check of a config save trims persisted
  input directory selections like the full prepare does, so an untrimmed entry matches its directory name.

- **Config saves, the music catalog and library scans stay exact under failures.** A main config save no longer
  fails because a persisted target filter uses a template from `template.yml`: the directory check reads the
  persisted sources with env resolution but without preparing them. Both config saves now fall back to the
  running config only when the counterpart file is confirmed missing; an unreadable counterpart (for example
  behind an untraversable directory) rejects the save. A music catalog read that finishes after a failed
  publication of its target is refused instead of serving the stale ids. A failed removal of a superseded
  catalog row after a series write counts as a scan error, so a manual library update no longer rebuilds
  targets from an incompletely reconciled catalog; the next scan retries the removal. The local library docs
  now state that disabling a nested scan directory does not stop serving its files through an enabled parent
  directory.

- **Series scans reconcile each series in one step.** When the first episode of a series is deleted or moves
  to the audio list, the series keeps its id with the remaining episodes and the moved file gets its own id,
  instead of the two sharing one catalog entry. Episodes below a failed directory listing stay in the series
  from every earlier row a merge brings together, and drop out once a successful listing shows them absent,
  with the catalog counts following. A superseded series or per-file row is removed only after the merged
  series is written, and a failed removal is retried on the next scan.

- **Media roots, config saves and the music catalog stay consistent.** Stream, download and HEAD in the music
  API and the shared local-file handler now use one root set of enabled scan directories only, so a disabled
  nested directory no longer makes the raw stream fail while HEAD answers. The main config save and the sources
  save resolve `${env:...}` placeholders in the saved counterpart file before checking directory names, and
  reject the save when that file exists but cannot be read instead of trusting the running config. A music
  catalog read that an invalidation overtakes retries once under the new generation and never serves the stale
  ids. When a catalog write and the removal of the old catalog both fail, the target serves an empty music set
  until the next successful write instead of the stale one. A series id now follows the input config: an input
  with a directory selection always uses an id derived from the series and the input name, and an input without
  a selection keeps the series id.

- **Library symlinks, series rebuilds and config saves are hardened.** Music API stream and download serve a
  file linked into a `follow_symlinks: true` scan directory again (the authorized link path now goes to the
  shared local-file handler, which checks the link path against the roots and uses the resolved path only as
  file identity); a track file replaced by a fifo no longer blocks the open. The main config save and the
  sources save now run under one shared lock and validate library directory names against each other's
  persisted file, so concurrent saves cannot persist a pair the next load rejects. Restricted album search
  sorts by the album name of the viewer's target. When an extension moves between the video and audio lists,
  a rebuilt series now removes the superseded per-file rows of all its episodes, and a series rebuild keeps
  episodes below a directory whose listing failed. Two library inputs selecting different directories of one
  series now publish two series entries (one per input) instead of overwriting each other in Xtream outputs.

- **Music API views stay exact under target filtering.** Album names, sort names and album search in `getAlbum`,
  `getSong` and `search3` now come from the visible tracks of the album, so a track outside the target no longer
  labels the album. `getPlayQueue` omits the playback position while the saved current track is hidden, like
  `getPlayQueueByIndex`. `getIndexes` stamps identify the exact index and target catalog pair, so a change of
  either side is reported. An unreadable target music catalog is no longer cached as empty, so the next request
  retries the read. Library files under a `follow_symlinks: false` scan directory now open with `O_NOFOLLOW`
  after the root check, so a symlink swapped in afterwards cannot redirect a read, a cover or a stream. The
  music API docs note the `updatePlaylist` index limit: `songIndexToRemove` counts the entries visible at update
  time.

- **Library scans, directory selection and target storage are hardened.** A scan whose discovery of a directory
  fails (unreadable, I/O error or missing) logs the failed path once and keeps the catalog entries below it
  instead of deleting them; only files a successful listing shows as absent are removed. Moving an extension
  between the video and audio lists reclassifies unchanged files on the next scan. A `library` input now filters
  a series episode by episode against its directories (the series is rebuilt from the remaining episodes and
  dropped only when none remain), and both library inputs honor the directory `content_type`: `music_library`
  reads `music` and `auto` directories only, `library` never reads `music`-only directories. Saving the library
  config now rejects renaming or removing a scan directory that an input still selects, instead of persisting a
  config the next load rejects. Target names that map to the same storage directory (for example `a b` and
  `a_b`) are rejected with an error naming both targets. A failed write of a target music catalog now removes
  the old catalog (the music API serves an empty set instead of stale access) and fails the run, and the catalog
  publishes inside the same protected publication as the outputs. Users with source editor access but without
  config read access now get the scan directory names in the input form. Scheduled library scans build their
  consumption plan after acquiring the library lock, so input changes while waiting are honored.

- **Library VOD and audio extensions are configured in two lists.** `supported_vod_extensions` (default `mp4`,
  `mkv`, `avi`, `mov`, `ts`, `m4v`, `webm`) replaces the single list for video files, and
  `supported_audio_extensions` (default `mp3`, `flac`, `m4a`, `aac`, `ogg`, `oga`, `opus`, `wav`, `wma`, `aiff`,
  `ape`, `wv`) carries the music extensions. The old key `supported_extensions` still loads as an alias of the
  VOD list, and new files are written with the new key. Known audio extensions found in an older config's VOD
  list are removed with a warning that names them; they are not added to a custom audio list automatically. An
  extension in both lists is a config error. The Web UI library config shows both lists, and the runtime config
  report lists both.

- **Music API aggregates, lists and stamps read the visible tracks only.** Artist album lists and the credited
  album artists of an album now come from the tracks of the user's target, so an album whose first track sits
  outside the target no longer credits that track's album artist. Album lists (`byYear`, `byGenre`, folder and
  the other kinds) and the search folder filter read the year, genres, folders and dates of the visible
  tracks only. `getIndexes` also reports a change when only the target catalog changed, and `getScanStatus`
  counts the visible tracks of the target.

- **New input type `music_library` puts music tracks into targets.** A `music_library` input reads the same
  local catalog as the `library` input and emits only the music tracks, while `library` keeps emitting only
  movies and series. Each track becomes a playlist item (title, `Artist - Title` name, album artist group with
  the new `library.playlist.music_category` fallback defaulting to `Music`, genres, year) that streams the local
  file like a movie item, so target filters, mapping and sorting see the usual fields, for example
  `Genre ~ "Jazz"` or `Url ~ "/music/kids/.*"`. The album name stays in the item description; filter albums by
  folder path, for example `Url ~ ".*/Kind of Blue/.*"`. Attach the input to a target to place its tracks in
  that target's M3U, Xtream or STRM outputs, next to the target's `subsonic` output for the music APIs (a
  target that reads only `music_library` inputs takes no IPTV outputs); leave it out and the target gets no
  music. The Web UI source editor offers the new type with the same form and rescan action as `library`.

- **Library scan directories carry names, and inputs select their directories.** Each
  `library.scan_directories` entry has an optional unique `name` (default: the last path component,
  de-duplicated with a numeric suffix). A `library` or `music_library` input can list `directories: [name, ...]`
  to emit only the files under those directories; without the list it emits every enabled directory as before.
  Scans now catalog only what enabled inputs consume: a directory used only by video inputs catalogs only video
  files, one used only by music inputs only audio files, and a directory no enabled input uses is not scanned.
  Skipping only skips work: its catalog entries (and those of an unconsumed kind) stay untouched, and a
  directory that gains a consumer again gets the normal incremental scan. Only a force rescan or a directory
  removed from `library.scan_directories` removes entries like a deleted directory. Music folders in the music
  API carry the directory name. The Web UI library config has a name field per
  directory, and the input editor shows a directory multi-select for `library` and `music_library` inputs.

- **Library inputs with no enabled directory emit nothing, and rejected source saves change nothing.** A
  `library` or `music_library` input whose selected directories are all disabled (or, without a selection,
  when no scan directory is enabled) now emits no items instead of the whole catalog; the catalog entries
  stay untouched, so re-enabling a directory restores them. Source saves and reloads are validated before
  they go live, so an invalid candidate (for example an unknown directory name) returns an error and the
  previous sources stay active. The update card of a `music_library` input no longer shows the empty video
  catalog counts, and the directory selector in the input editor has an explanation text.

- **The music API serves each user the music of the user's target.** Browse, search and list answers (folders,
  indexes, artists, albums, genres, random and genre songs, search and the starred lists) hold only the tracks
  of the target that carries a `music_library` input and a `subsonic` output for the user, split by that
  target's filters (for example
  `Genre ~ "Jazz"` or a directory-limited input). Album song counts and durations, artist album counts and genre
  counts come from the visible tracks only, so an album with 2 of 3 tracks in the target shows `songCount` 2. A
  target without music gives empty lists. Every endpoint that takes an id (song, album, artist and directory ids in
  browsing, streaming, download, cover art, lyrics, stars, ratings, scrobbles, playlist and play-queue saves,
  bookmarks, similar and top songs) answers an invisible id exactly like an unknown one (error 70, the same HTTP
  status as an unknown id on binary routes) and stores nothing for it. Starred lists, playlist counts and durations,
  play queues, bookmarks and now-playing hide tracks outside the target without deleting them, public playlists are
  filtered by the viewer's target, and hidden entries reappear unchanged when the target carries them again.

- **Your local music library now has a Subsonic/OpenSubsonic API.** Scan a directory with `content_type: music`
  (or `auto`), enable the new `subsonic:` block in `config.yml`, and give a user the `music` player feature, and
  music clients such as Symfonium, Feishin, Tempo and Amperfy can browse and stream the library from the Tuliprox
  base URL under `/rest`: ID3 and folder browsing, search, lists, cover art, lyrics (embedded text and `.lrc`
  sidecars), Range streaming, and ffmpeg transcoding for clients that ask for another format or bit rate.
  Playlists, stars, ratings, play counts, play queues and bookmarks are kept per user, and scrobbles can be
  forwarded to ListenBrainz or Last.fm. Sign-in uses the usual Subsonic token auth; an optional per-user music
  password (`subsonic_password`) can be set so the music API accepts only it and it never grants IPTV access, and
  plain-text `p=` auth stays off unless `legacy_plaintext_auth` is enabled. Music reaches M3U and Xtream outputs
  only through a `music_library` input attached to a target. See [Music API](docs/src/configuration/music-api.md).
  Downgrade note: stored user records gain a field for the music password, and older versions cannot read them
  after this update.

- Music password and Subsonic config saves are validated before they are stored: a duplicate
  `subsonic_password` is refused on user and api-proxy saves, and an enabled `subsonic:` block with a zero
  transcode cap, incomplete Last.fm secrets, or an unusable ListenBrainz URL is refused on the main config
  save. A server that already has a duplicate music password still starts; apiKey auth stays off for that
  value until it is fixed.

- **Manual account exclusions are kept.** An excluded account now stores why it is excluded:
  `account_disabled_reason: manual` on the root account, on an alias, or in the optional batch CSV
  column of the same name. Panel renewals and credential updates clear only automatic exclusions
  (a missing reason means automatic, as before), and the expiry worker never queries a manually
  excluded root account. In the web UI, excluding an account in the input or alias form stores it as
  manual, the `account_disabled` checkbox explains the difference to `enabled`, and `enabled` is now the
  first field of every input and alias form.

- **Catch-up can be switched off or limited per channel.** The mapping DSL gains the writable `@catchup` field for
  live channels: `@catchup = "0"` removes the Xtream archive flags and the M3U catch-up attributes, a positive day
  count limits the archive window to at most that many days (never beyond the provider window), and timeshift
  requests for a switched-off channel answer `404`. Manual playlist overrides accept `catchup` for live items with
  the same meaning. The switch-off takes precedence: a later `@time_shift` or override `time_shift` does not bring
  catch-up back on that channel. A positive limit also caps configured EPG/VOD replay in the listing, the guide,
  and replay selection, and native Flussonic archive requests inside the limit keep working while older ones are
  refused. A timeshift request outside every failover group member's window answers `404` instead of falling back
  to a switched-off representative, and a switched-off `.m3u8` request keeps its `404` when a fallback manifest
  is served. Failover group members whose provider states catch-up without a duration are no longer capped at
  one day for timeshift selection; the provider decides.

- A target refresh no longer drops newly visible channels from a filtered Xtream XMLTV guide or applies
  catalogue replay flags from an older listing to the new Live rows. The filtered M3U XMLTV guide now also
  uses the content filter of the publication it serves.

- **Player sync API renamed to generic sync.** The end-to-end encrypted sync routes moved from
  `/api/v1/me/vesper-sync` to `/api/v1/me/sync`, the user/plan feature flag is now `player_features.sync`,
  the capabilities fields are `sync` and `sync_path`, and the app header is now `X-Player-App: <app>/<version>`.
  The old names (the `/me/vesper-sync` routes, `player_features.vesper_sync` in existing configs, the
  `X-VesperTV-App` header, and the `vesper_sync`/`vesper_sync_path` capability fields) keep working as
  deprecated aliases until clients have switched. Rename the flag when you next edit the config; stored
  sync data is unchanged.

- **Large external EPG guides no longer stall playlist updates.** The XMLTV parser now skips
  programmes of channels the playlist does not use, and programme/channel children nothing reads,
  while streaming instead of building them first. Updates with multi-hundred-megabyte guides such
  as the epg.guru 7-day feeds finish much sooner, and each XMLTV source now logs when its parse
  starts and how long it took, with the accepted channel/programme counts, at debug level.

- **Multiple accounts of one input now form a pool.** Tuliprox reads the root account and its aliases as account
  slots of one input, tracked per account. The new `pool_strategy` option picks the account for a new stream in a
  priority group, a refused account cools down briefly, and M3U downloads move on only after HTTP 401 or 403. The
  editor gains an **Account disabled** toggle and collapsible alias rows; the health banner shows one row per pool
  with a row per member.

- **Alias, connection and batch CSV fixes.** Refreshed expiry dates are kept on aliases, active connections are
  reported per account, and Stalker alias presets are inherited from the input unless set on the alias. Batch CSV
  values with separators are now quoted (marker line `#!quoted-fields`), and `${env:...}` placeholders expand
  per field after the split.

- **Cancelled channel and stream starts clean up exactly once.** A cancelled radio start no longer leaks
  its remuxer subscription, encoder viewer, placeholder session, or retired runtime: the inserting call owns
  the cleanup, retired runtimes leave the radio handoff chain once their last listener ends, and the README
  hardware-encoding line no longer claims VideoToolbox for the Docker image (it is macOS only).

## ⚠️ Breaking Changes 3.4.0

- **Deprecated `vesper_sync` player sync aliases removed.** Use the generic names introduced earlier; stored sync data
  under `<storage_dir>/sync/` is unchanged:
  - Config key `player_features.vesper_sync` on users and plans is removed in favor of `player_features.sync`. Because
    `player_features` rejects unknown fields, configs that still set `vesper_sync` fail to load at startup or reload
    with ``unknown field `vesper_sync` ``.
  - Routes under `/api/v1/me/vesper-sync/*` are removed; use `/api/v1/me/sync/*`.
  - Capability fields `vesper_sync` and `vesper_sync_path` are removed from `GET /api/v1/me/capabilities`; use `sync`
    and `sync_path`.
  - Request header `X-VesperTV-App` is no longer read or logged; send `X-Player-App: <app>/<version>`.

- **Duplicate input or alias names across inputs now fail config loading.** Connection counters and health are
  keyed by account name, so a repeated name would silently share state. Rename the duplicate input or alias; the
  error names both inputs.

- **Playlist updates, library scans, GeoIP and IMDb downloads and plugin tasks now run on a job queue.** See
  [Background Job Queue](docs/src/configuration/jobs.md). What clients see changes in these places:
  - `POST /api/v1/playlist/update` queues up to 16 updates instead of one. A request for the same work as an update
    that is still waiting is merged into it and gets that update's run id. A refused request answers `409` (queue
    full) or the new `429` (the caller's `per_source_limit` is used up), with a `JobRejectedDto` body (`error`,
    `reason`, `queued`, `queue_size`, `retry_after_secs`) and a `Retry-After` header. Clients that only read `error`
    keep working.
  - `POST /api/v1/library/scan` no longer answers `400` while a scan runs: the request is queued, or merged into a
    waiting scan, and the `202` body carries the `job_id`.
  - A request to the IMDb ratings or GeoIP update endpoint while that download runs joins the running download and
    answers when it finished, instead of answering `409` or starting a second download. `409` now means the queue is
    full, or the queued request was cancelled or expired before it ran.
  - `POST /api/v1/plugins/{id}/tasks/{task}/run` waits for a run of the same task that is already going, then runs
    ahead of waiting scheduled fires, instead of answering `409`.
  - The plugin call `request-playlist-update` answers `busy` only when the queue is full.
  - A scheduled update that names a target which no longer exists now fails. Before, it fell back to the forced
    targets, or to every target without `-t`.
  - The failover-group apply endpoint and the media-server refresh endpoint answer a refused request with the same
    `JobRejectedDto` body and `Retry-After` header as `POST /api/v1/playlist/update`.
  - Plugins subscribed to `job.changed` receive the event without `source.id`, `requested_by` ids and `result`.
- **Plugins built with this SDK need this tuliprox version.** The SDK's generated world now imports the new
  `host-v1-3` interface, so a plugin built against it does not load on an older server. Plugins built with an older
  SDK keep loading unchanged.

- **Downgrading requires refreshing or restoring the EPG.** Older versions cannot read any EPG rows written by this
  version, even if `options.epg_output.vod_catchup` was never enabled. When downgrading, remove `vod_catchup` if
  configured and restore the pre-upgrade guides or refresh targets with the older binary. See
  [Use the VOD catalogue as an Xtream archive](docs/src/configuration/source.md#use-the-vod-catalogue-as-an-xtream-archive).

- **Recording quota keys renamed.** Under `video.recording.quota`, `default_private_bytes`, `per_user_bytes` and
  `shared_bytes` are now `default_private`, `per_user` and `shared`. They accept plain byte counts and human-readable
  sizes such as `50GB` or `500MB` (binary units, `50GB` = 53687091200 bytes). The old key names stay accepted as
  aliases, so existing configs load unchanged; 3.3.206 rejected them and failed at startup with
  ``unknown field `default_private_bytes` ``. Rename the keys when you next edit the config.

- **Web UI sessions must sign in again once.** The new `recording.share` permission bumps the permission schema version to 6,
  so tokens issued before the update are rejected with `X-Token-Refresh: required` and the Web UI returns to the sign-in page.

- **Notifier plugins read routing from `ext.messaging.routing`.** A notifier plugin joins the messaging config through
  `ui.config_extensions` with `section: messaging`. Its fields appear on the Web UI messaging page and are stored in
  `plugins.plugins[].settings.ext.messaging`. The host reads the channel routing only from `ext.messaging.routing`. The
  top-level `routing` key in plugin settings is ignored. There is no migration; move the value by hand.

- **API user database migration refuses unresolved field assignments or unverifiable recovery history.** Untracked
  legacy databases migrate automatically when every record is unambiguous. Tracked databases requiring reconstruction
  need verified field-named recovery history bound to their identity and revision.
  Unresolved `plan`/`filter` assignments and missing, invalid, foreign, or stale bound history require offline repair;
  refused migrations preserve the original database. Back up the complete configuration directory, including
  the database, WAL files and `api_user_recovery/`, before upgrading. Use the following repair workflow:
  `--user-db-get /app/config/api_user.db --user-db-output users.json`, edit unresolved field assignments,
  `--user-db-check /app/config/api_user.db --user-db-input users.json`, then
  `--user-db-set /app/config/api_user.db --user-db-input users.json`. Get exports all users without passwords or tokens.
  Check is read-only; set repeats validation, creates a backup and publishes the complete repaired user set. A database
  whose records are already unambiguous is repaired by `--user-db-set` alone. A pending write-ahead log blocks get and
  check; set archives the database, log and recovery history first and then replays it. Stale exports, open
  assignments and missing or duplicate users prevent replacement. Each assignment requires a reliable field-named
  source; otherwise restore a complete matching backup or explicitly establish a new access policy. See
  [API User Database Offline Repair](docs/src/operations-debugging.md#api-user-database-offline-repair).

- **The in-memory log ring buffer behind the Web-UI Live Logs now follows the root log filter.** Previously,
  the ring buffer stored every record that passed the global maximum log level, exposing noisy dependency logs
  and foreign-crate debug records even when stdout filtered them out. The ring buffer is now gated directly on the
  root filter (`log.log_level` and module specifications), ensuring the Web UI stream matches stdout. This applies
  unconditionally, whether external syslog shipping is enabled or not.

- **Unused `media_server` options removed.** The input keys `media_server.playback` (`direct_play_only`,
  `allow_transcode`, `playback_info_policy`, `preflight_streams`), `media_server.image_policy`,
  `media_server.catalog.refresh_mode`, `media_server.catalog.refresh_on_startup`, `media_server.catalog.include_paths`
  (alias `include_file_paths`) and `media_server.catalog.include_user_state` never had an effect and are no longer
  accepted. Configurations that still contain them fail to load with `unknown field`; remove these keys.

- **Web UI sessions must sign in again once.** The new maintenance permissions bump the permission schema, so tokens
  issued before the update are rejected with `X-Token-Refresh: required` and the Web UI returns to the sign-in page.

- **`playlist.watch.changed` carries every watch change of one update.** The payload is now
  `{ target, changes: [...] }`, where each change has a `kind` (`groups_added`, `groups_removed`, `channels_added`,
  `channels_removed`). Templates using `{{watch.group}}`, `{{watch.added}}` or `{{watch.removed}}` must be updated:

  ```handlebars
  {{!-- before --}}
  {{watch.group}}: {{#each watch.added}}{{this}} {{/each}}
  {{!-- after --}}
  {{#each watch.channels_added}}{{group}}: {{#each items}}{{this}} {{/each}}{{/each}}
  ```

- **`clear_invalid_epg_ids` moved to `epg_output.clear_invalid_ids`.** The target option now sits next to the other
  EPG id output options. The top-level `options.clear_invalid_epg_ids` and its legacy alias `options.required_epg` are
  rejected while loading. To migrate, move the value:

  ```yaml
  options:
    epg_output:
      clear_invalid_ids: true
  ```

  In the Web UI the toggle is now part of the **EPG Output** group of the target options.

- **Recordings use the local API listener.** `api.host` must resolve locally to the
  listener; wildcard binds use loopback. `web_ui.player_server` and public `api-proxy.yml`
  servers no longer select recording capture URLs. Recording headers now apply to the
  provider request, including HLS follow-ups. See [DVR](docs/src/operator/dvr.md).

- **`video.download` is now `video.recording`, and VOD/series downloads are recordings.** Live
  captures and VOD/series transfers share one queue and one configuration block. A configuration
  that still contains `video.download` is rejected while loading. To migrate:
  - rename `video.download` to `video.recording`;
  - move the keys of the former nested `video.download.recording` block (`enabled`,
    `container_format`, `timezone`, `filename_template`, padding, `retention`, `disk`, `quota`,
    `notifications`, `fallback_bytes_per_minute`) up into `video.recording`;
  - replace `download_priority` and `recording_priority` with the single `priority`;
  - keep one `directory`; the former download directory and recording directory are no longer
    separate.

  The `/api/v1/file/download*` and `/api/v1/file/record` routes are removed; recordings are created
  and controlled through `/api/v1/recording/*`. The permissions `download.read` and
  `download.write` are removed and decode to nothing, so a groups file that still lists them loses
  them; grant `recording.read` / `recording.create` / `recording.manage` / `recording.delete`
  instead.

- **The DVR recording queue is now a recoverable B+Tree, and does not migrate.** The queue moved
  from `storage_dir/recordings_state.json` to `storage_dir/recordings.db`, with a
  schema-versioned recovery history under `backup_dir/recordings_recovery/`. An existing
  `recordings_state.json` is ignored: the queue starts empty on upgrade. The queue also fails
  closed now — a database that is ahead of every surviving recovery generation refuses to start
  rather than silently adopting a queue it cannot account for.

- **`recording.write` is split into `recording.create`, `recording.manage` and
  `recording.delete`.** The removed name decodes to nothing, so a groups file that still lists
  it loses the permission rather than gaining one of the replacements. The permission schema
  version is bumped, so tokens issued before the split fail closed and clients must
  re-authenticate.

- **Recording files are stored owner-independently.** The layout is `<recording-root>/<rel>`
  with no `users/<owner-id>/` or `shared/` component. Recordings written by an earlier build are
  not found at the new location and must be moved, or re-recorded.

- **The per-input resource policy is gone again.** `resource_policy` (with `allowed_hosts` / `allowed_networks`) is no
  longer a valid input field, so configurations written for that feature are rejected while loading, and resource links
  minted by it are no longer accepted. Resource destinations are classified instead of configured: a destination on a
  private network is proxied, a public one may be handed to the client directly. Resource links that were issued
  before this change (the `obscure_text` format) are rejected as well, so an EPG a client has already cached shows
  broken icons until the EPG is fetched again.

- **The Web UI WebSocket protocol is now version 4.** Playlist update completion messages carry the correlated
  run ID and execution order instead of a bare status. Reload existing browser tabs after upgrading the server;
  version-3 clients are rejected during the handshake rather than receiving incompatible update messages.

- **Smart EPG normalization now preserves XMLTV ID separators by default.** The default `normalize_regex` changed from
  `[^a-zA-Z0-9\-]` to `[^a-zA-Z0-9._\-]`. Existing configurations that explicitly set the former pattern keep the
  legacy separator-removal behavior; remove the override or use the new pattern to adopt the new default.

- **STRM names now use the processed target title by default**: Previously, STRM folders and filenames preferred the
  media metadata name. Existing STRM targets that must retain that behavior need `use_metadata: true`; otherwise the
  next export can generate different paths, and `cleanup: true` can remove the old files.

- **Shared Input Skip Option Names**:
  - Input options now serialize as `skip_live`, `skip_vod`, and `skip_series` instead of the old
    type-prefixed `xtream_skip_*` / `stalker_skip_*` names.
  - Existing config files remain read-compatible because the old names are still accepted as aliases.
  - This is still a breaking change for generated config, API payloads, docs snippets, and any tooling that depends on
    the old serialized field names.
- **Staged inputs reworked into a first-class `staged` input type.** The old nested `staged:` block on
  provider inputs (with `enabled`, `live_source`, `vod_source`, and `series_source`) has been removed.
  A staged source is now its own input with `type: staged`. It points to one non-staged `m3u` /
  `xtream` provider through `staged.for_input`, and `staged.clusters` selects which clusters (`live`,
  `vod`, `series`) are overlaid by the staged playlist. Inside such a cluster of an `xtream` provider each staged group
  replaces the provider category it belongs to, matched by the staged channels' stream IDs and only then by category ID
  or group title; provider categories without a staged counterpart stay as they are. For any other provider type the
  selected clusters are replaced entirely by the staged groups, and the clusters not selected are loaded from the
  provider input itself. The merged result is stored under the provider input, so playlist delivery and stream/API
  routing continue to use the provider. See
  [Staged Sources](docs/src/configuration/source.md#25-staged-sources-staged) for the matching rules.

  Before:

  ```yaml
  inputs:
    - name: provider_a
      type: xtream
      url: http://provider-a.tv/player_api.php
      username: alice
      password: secret
      staged:
        url: http://lists.example/list1.m3u
        type: m3u
        live_source: staged
  ```

  After:

  ```yaml
  inputs:
    - name: provider_a
      type: xtream
      url: http://provider-a.tv/player_api.php
      username: alice
      password: secret
    - name: provider_a_list
      type: staged
      url: http://lists.example/list1.m3u
      staged:
        provider: provider_a
        clusters: [live]
  ```

  A staged input cannot be linked directly to a target. It must reference an existing non-staged `m3u` /
  `xtream` provider input, and each provider can have at most one staged overlay. Staged inputs do not
  use `priority`, `max_connections`, or `cache_duration`; the linked provider controls stream limits and
  refresh cadence.

- **Case-insensitive EPG channel-id matching**: EPG channel-id matching is now case-insensitive (ASCII). Ids are no
  longer lowercased when parsed — output preserves the source's original case. Users whose sources provide MixedCase
  ids will see MixedCase ids in the M3U/XMLTV output instead of the previously-lowercased form; downstream players may
  re-map affected channels once. Supersedes #688 (M3U tvg-id lowercasing removed).

- Removed the `plex` STRM export style. Existing STRM outputs configured with `style: plex` must switch to `kodi`,
  `emby`, or `jellyfin`; Plex use cases should use the HDHomeRun integration instead. Existing generated TMDB marker
  paths remain read-compatible, but `style: plex` is no longer accepted in configuration.

- **`web_ui.auth.token_ttl_mins: 0` no longer means "never expire".** A configured `0` used to mint tokens with a
  ~100-year lifetime — a permanent bearer credential written as if it were a configuration convenience. `0` now falls
  back to the 24-hour default, and anything above the 30-day ceiling (`43200` minutes) is clamped; both log a warning
  naming the effective lifetime. Deployments that relied on `0` for long-lived tokens must set an explicit value within
  the ceiling, and their clients will start re-authenticating.

- **A missing, malformed or wrong-scheme `Authorization` header now answers `401`, not `403`.** The auth extractors all
  returned `403 Forbidden` for a request that never authenticated at all, and sent no `WWW-Authenticate` challenge — so
  a `401` from this server was never a well-formed `401`. Responses now carry the challenge for the scheme the endpoint
  wanted. Only an unresolvable peer address stays a `400`. Clients that branch on `403` to mean "not signed in" need to
  handle `401`.

- **Notification event ids replace `MsgKind`.** `messaging.notify_on` is now a list of glob patterns over dotted
  `domain.event` ids — `*`, `recording.*`, `provider.*.expired`, and a leading `!` to exclude, so
  `["*", "!system.info"]` reads the way it looks. Every legacy `MsgKind` name (`info`, `stats`, `disk_alert`, …) is
  still accepted and resolves to its canonical id, but the config is **rewritten in canonical form the next time it is
  saved**. Existing template filenames keep working; template maps are now keyed by event id wire name.

- **Secrets are masked in config API responses.** `GET` of the main config previously returned `config.yml` in full to
  any client holding `ConfigRead`, including the Telegram bot token, the Pushover token and user key, and any
  `Authorization` header configured on the REST channel. Those — plus the new ntfy token, Gotify token and REST signing
  secret — are now masked on the way out. A save restores any secret the client echoes back still masked, so a Web UI
  round-trip cannot overwrite a real token with the mask; a genuinely changed secret still writes through. Tooling that
  read provider credentials out of the config endpoint can no longer do so.

- **A failed local library scan is now `library.scan.failed`, not `library.scan.completed`.** The taxonomy mapped
  `LibraryScanProgress` to the completion id whatever the summary said, so the failure path reached operators as
  "A local library scan finished" at info severity. Failure now takes its own id at error severity, discriminated on
  the status the payload already carries. A `notify_on` glob such as `library.*` or `library.scan.*` picks the new id
  up; a subscription naming `library.scan.completed` exactly will stop being told about failed scans and needs the new
  id added.

## 🌟 New Features 3.4.0

- **Named outgoing proxies (`proxies:`) with per-provider, per-input, and per-alias routing.** `config.yml` now
  accepts a `proxies:` list alongside the global `proxy:` default. Each entry defines a named outgoing proxy (`name`,
  `url`, optional `username`/`password`) or a direct connection (`direct: true`, bypassing both global `proxy:` and
  process proxy environment variables), and lists the `providers`, `inputs`, and `aliases` it serves (at most one proxy
  per object). Precedence follows `alias > input > provider > global proxy:`, applied to the account actually serving
  each request (including after allocation or failover to another alias), and managed in the Web UI under Config ->
  Proxy with multi-select pickers from the loaded sources. Redirects follow the assigned proxy while resource
  redirects to private/LAN hosts connect directly. Behavior change: Stalker streams now use the configured proxy
  (including global `proxy:`) instead of always connecting directly. See
  [Named Outgoing Proxies](docs/src/configuration/config.md#named-outgoing-proxies-proxies).
- An invalid global `proxy:` now fails closed for every request and ffprobe probe instead of falling back to a
  direct connection or process proxy variables, and proxy error messages no longer include proxy credentials.
- Saving or loading a config with an invalid `proxy:` or `proxies:` url is now rejected with a clear error.
- Resource images and Xtream expiry checks now follow the credentials in the URL to the owning account route, and a
  probe URL without a matching account fails for Xtream inputs instead of using the root route.

- **Per-user Xtream category order.** The user bouquet editor in the Web UI has two tabs, whitelist/blacklist and
  category order. The category order tab has a section per Xtream cluster: provider order (default), A-Z, Z-A, or
  custom with drag & drop and move up/down. The Xtream `get_live_categories`, `get_vod_categories`, and
  `get_series_categories` answers follow it, so players that sort by these lists show the user's order. A-Z and Z-A
  include categories that the target publishes later; a custom order lists the ordered categories first and new ones
  after them. The `Recordings` category stays last. M3U playlists and stream lists keep the provider order. The order
  is stored in `xtream_category_order.json` in the user directory, and `/api/v1/user/playlist/bouquet` has the new
  optional field `xtream_order` (an omitted field keeps the stored order).

- **User bouquet blacklist mode.** The user bouquet editor in the Web UI offers whitelist (show only the selected
  groups) and blacklist (hide the selected groups) per Xtream and M3U output. In blacklist mode a group that the
  target publishes later is visible without editing the bouquet. Switching the mode keeps the visible groups. Existing
  bouquets stay whitelists. A blacklist is one file per output (`xtream_bouquet_exclude.json`,
  `m3u_bouquet_exclude.json`) in the user directory that is written atomically and takes precedence, so a mode switch
  takes effect for all categories at once and an older version ignores it and shows all groups. A switch to whitelist
  that would hide every group of a category is refused, because an empty whitelist means unrestricted. The
  `/api/v1/user/playlist/bouquet` payload has the new fields `xtream_mode` and `m3u_mode` (`whitelist` or
  `blacklist`, default `whitelist`); it answers `500` when a stored bouquet file cannot be read.

- **Matchday English rugby league: Super League and RFL Championship.** Matchday (`plugins/integrations/matchday`)
  gets a TheSportsDB provider and two leagues, `super-league` and `rfl-championship`. A run fetches one
  `eventsday.php` request per league and stale window day and keeps its own `thesportsdb:backoff` wait. Team lists
  come from `search_all_teams.php` merged with the teams of the fetched games, because the free API key caps every
  list at 10 entries. Capped days (3 events under the free key) and forward team schedules (`team_schedule_days_ahead`,
  up to 8 rounds per league) are completed via `eventsround.php`. New settings `thesportsdb_api_key` (blank uses the
  free key `123`; never logged) and `thesportsdb_base_url`. Stream names such as `Betfred Super League: Wigan v St
  Helens` or `Betfred Championship: Halifax v Barrow` resolve to the new leagues; soccer `Championship` streams do not.

- **TMDB fallback rating source (`imdb_then_tmdb_then_provider`).** Added the `imdb_then_tmdb_then_provider` option to
  `metadata_update.imdb.rating_source` (config, Web UI selector across all locales, and explorer rating origin/detail
  view). It selects the effective rating in the order IMDb (with votes >= `min_votes`), then TMDB `vote_average` stored
  on VOD and series items during TMDB enrichment (ignoring `0.0` / out-of-range values), then the provider rating. When
  active with `metadata_update.tmdb.enabled` and input `resolve_tmdb`, items that already have a TMDB id and release
  date are queued to backfill a missing TMDB rating.

- Set `options.epg_output.catalog_movie_metadata: all` to show the viewer's movie editions throughout the target's
  Xtream guide, including channels added on later refreshes (#1044). Existing channel lists and replay settings are unchanged.

- **Catalogue movie details in Xtream XMLTV (#1028).** Channels listed under
  [`options.epg_output.catalog_movie_metadata`](docs/src/configuration/source.md#show-catalogue-movie-details-in-the-xtream-guide)
  show titles, synopsis, directors, cast, genres and the poster from the viewer's matching VOD edition. The programme's
  `<icon>` and XMLTV 1.4 `<image type="poster">` share the poster URL; neither appears if the edition has no usable
  poster. Stored backdrops appear as `<image type="backdrop">` in catalogue order. Opening a numbered movie backdrop
  now serves that image instead of always returning the first. Each match has a `Film` category; `Documentary` comes
  first if the edition lists that genre. `<star-rating>` skips zero and out-of-scale scores. A stored five-point
  score keeps its scale when there is no usable ten-point score, unless `metadata_update.imdb.replace_rating`
  supplies a replacement. A stored content classification such as `PG-13` appears
  separately in `<rating>`. `<date>` carries the year shown in `get_vod_streams`, if known.
  The schedule and archive markers still describe the airing. Off by default; does not require `vod_catchup`.

- **Shared-only DVR via `player_features.private_recordings`.** Added the optional boolean `player_features.private_recordings`
  (default `true`, configurable on plans and proxy users with field-by-field user override, exposed in
  `GET /api/v1/me/capabilities` as `private_recordings`, and editable in the Web UI plan and user forms). Setting
  `private_recordings: false` with `recording: shared` lets an operator grant shared recording creation without
  allowing private recordings or enabled private recurring rules (`403` on a private create and on a rule create or edit
  that leaves an enabled private rule; existing private rules produce no new recordings). Existing private recordings
  remain readable, cancellable and deletable by their owner; existing private rules can still be disabled, switched to
  shared or deleted.

- **Background job queue.** Long-running work runs as jobs in named lanes, each with its own queue size, parallel
  limit, history and metrics: `playlist_update`, `library_scan`, `geoip_update`, `imdb_ratings_update` and
  `plugin_task`. Every source of that work goes through it: the Web UI and REST API, MCP, media-server refreshes,
  failover, plugins, schedules, startup and metadata-triggered updates. See
  [Background Job Queue](docs/src/configuration/jobs.md).
  - **Parallel playlist updates.** With `process_parallel: true`, `jobs.playlist_update.max_parallel` (default 1)
    runs updates of unrelated targets at the same time; `process_parallel` stays the one switch for update
    concurrency, so while it is off updates run one at a time (with a warning when `max_parallel` is above 1). Each
    run takes its `sequential_group`, input and target commit locks process-wide in a fixed order, so concurrent
    runs never refresh the same input, overlap inputs of one `sequential_group` or publish the same target at once,
    however they were started. The queue knows the same resources (targets, the inputs they read, those inputs'
    sequential groups, defined once in the processing crate) and does not start a job that would only wait on one;
    a waiting job is never overtaken by a later one of the same priority needing the same resource. A higher-priority
    job, or one an operator promotes, may start first.
    An update of every target runs alone.
  - **Reservations follow the sources a job runs against.** The queue resolves a job's targets and resources each
    time it considers starting it, and the run reads exactly that sources snapshot. A scheduled update whose named
    target is gone fails instead of updating every target; an update queued with ids is resolved again by name
    after a reload or a restart with persisted jobs, and fails when it pinned an input action, a contents
    replacement or a scope. A cancelled update also stops while it is still setting up.
  - **Merged requests stay with every requester.** `requested_by` lists each source whose request a job answers; a
    plugin can follow such a job with `job-status`, but not cancel it while others wait on it.
  - **Updates share EPG downloads.** Runs that read the same EPG source (same source type, URL, request method,
    effective headers and ICS `max_download_bytes` limit) download it once when they reach the download within two
    minutes after a download completes, parallel or one after the other, instead of once per run. Inputs that name
    the same fixed `persist` path overwrite each other's stored playlist and EPG files; loading the sources now warns
    about them.
  - **`sequential_group` holds without `process_parallel` too.** Inputs sharing a group never refresh at the same
    time across concurrent updates either; a fully sequential update never contends for it.
  - **Queue behaviour.** Waiting jobs start by priority: people first (Web UI/API, MCP, media server, failover), then
    plugins, then schedules, startup and metadata triggers. **Move to front** reorders by hand. An identical waiting
    request is merged instead of queued twice. Waiting jobs can be cancelled, expire after `pending_ttl_secs`, and
    are limited per source (`per_source_limit`). They can survive a restart with `persist_pending`. A persisted
    playlist update whose sources changed meanwhile is re-resolved by target name. An update that pins an input
    action, a contents replacement, or a scope fails instead.
  - **Cancelling running jobs.** A running playlist update stops the way the update deadline stops it: work still
    preparing is abandoned, targets already being written finish. A running plugin task's call is dropped. Library
    scans and GeoIP and IMDb downloads cannot be stopped midway; a waiting one can.
  - **Metrics and history.** Per lane: accepted, merged, rejected, expired and cancelled requests; current and peak
    queue length; success rate; average, 95th percentile and maximum wait and run time; the last success per target
    and input; and the last `history_size` (default 30) finished jobs, with what each produced.
  - **REST API.** `GET /api/v1/jobs`, `/jobs/metrics`, `/jobs/{lane}` and `/jobs/{lane}/{id}`;
    `DELETE /jobs/{lane}/{id}` cancels; `POST /jobs/{lane}/{id}/promote` moves a waiting job to the front. Each lane
    takes the permission of its feature (`playlist.*`, `library.*`, `system.*`).
  - **Events.** Every change publishes `job.changed`, on the websocket to sessions that may read the lane and to
    plugins that subscribe.
  - **Web UI.** A **Jobs** page with the queue of every lane you may read, one metrics tile per lane on the
    Stats view, **Config → Jobs** to edit every lane, and messages that say when a request was refused and when to
    retry.
  - **Plugins queue jobs (`host-v1-3`).** `enqueue-job(lane, args)`, `job-status(lane, id)` and `cancel-job(lane, id)`
    let a plugin queue playlist updates (`playlist_write`), library scans and GeoIP and IMDb downloads (the new
    `system_jobs` capability) and runs of its own tasks, and follow or cancel the jobs it queued. A plugin may hold at
    most `per_plugin_limit` waiting jobs per lane (default 4). The SDK wraps the calls in a `jobs` module with mock-host support. See
    [Queueing jobs](docs/src/plugins/host-api.md#queueing-jobs-host-v1-3).
  - **Plugin tasks as jobs.** Scheduled fires, "run now" and plugin-requested runs share the `plugin_task` lane:
    different tasks run side by side (default 4), one task never twice at once, and the task's manifest
    `concurrency` still decides what a fire while it waits or runs does.
  - **MCP job tools.** `list_jobs` and `get_job` read the queues; `cancel_job` and `promote_job` (write tools, hidden
    under `mcp.read_only`) cancel or reorder a job.
  - Waiting playlist updates recompute which targets and inputs they touch when the sources are reloaded, so a reload
    while a job waits cannot leave it guarding the wrong targets.
  - **Retries, a run-time limit and a kept history.** Every lane takes `retry_attempts` and `retry_backoff_secs`
    (a failed job goes back in the queue under the same id and waits twice as long each time, up to an hour; off
    by default), `max_run_secs` (a job that runs past it is flagged `timed_out` and stopped where it can be; off by
    default) and `persist_history` (finished jobs are kept in `<storage_dir>/jobs/<lane>.history.json` and loaded at
    startup; on by default). A failed, partial, expired or cancelled job can be queued again with
    `POST /jobs/{lane}/{id}/retry` or the **Retry** button, until the server restarts; `DELETE /jobs/{lane}/history`
    clears a lane's finished jobs.
  - **`job.alert` notifications.** A job that ran past `max_run_secs`, waited past the new `wait_alert_secs`, or
    failed its last retry raises `job.alert` on the existing event bus: subscribe to it in `messaging.notify_on`, a
    channel's `routing.notify_on`, or a plugin's manifest like any other event. An ordinary failure without retries,
    timeouts or wait delays is still reported only by the feature that ran it; a channel subscribed to both a feature
    failure event and `job.alert` receives both when a job also hits one of those alert conditions (such as failing
    its last retry).
  - **A tidier Jobs page.** One read of every lane, a summary of what is running, waiting and failed in the last
    24 hours, lane tabs with the count of running and queued jobs, and a **Failed only** toggle. Lanes with work come first and idle ones shrink to a
    header and their history. Failures are marked in the history, and a job being retried shows its attempt, when
    the next one starts and why the last failed. The playlist update page no longer shows a queue.

- **Failover groups: manual mode, member selectors and shared groups (#1021).** `failover_groups.mode: manual` (global
  or per target) switches automatic grouping off, so only groups from the failover files and DSL/plugin-forced groups
  are created. Manual group `members` and correction `order` accept selectors (`name`, `title`, `name_regex`,
  `group`, `epg_channel_id`, combined with `input`) that are resolved on every playlist update; unresolved and
  ambiguous selectors are reported instead of picking a channel. `name_regex` adds every match in a fixed order, so
  `policy: priority` follows the configured order independent of playlist order and stream ids. Manual groups with
  `shared: true` can use the same channels with their own member order, metadata and member ids. The editor shows
  the rules with their result, a **Shared** switch and the mode setting. Existing `input`/`stream_id` entries are
  unchanged.

- **French (`fr`) Web UI localization.** Added complete French (`fr`) translations across all 3,050 keys of the core
  frontend (`frontend/public/assets/i18n/fr.json`), registered `{ "code": "fr", "label": "Français", "dir": "ltr" }` in
  `frontend/public/assets/i18n/index.json` and `frontend/src/i18n.rs`, and added `fr` plugin locale support to
  `youtube-input` (`plugins/inputs/youtube-input/ui/locales/fr.json`, alongside existing `matchday` `fr` support).

- **Matchday Jolpica-F1 provider (`f1-jolpica`).** Added an Ergast-compatible Jolpica-F1 provider
  (`https://api.jolpi.ca/ergast/f1`, configurable via `jolpica_base_url`) to Matchday (`plugins/integrations/matchday`).
  Fetches season calendars and sessions once per needed season when a window day is stale, enriches only in-window
  races with qualifying grids, sprint/race results, or pre-race driver/constructor rosters from `driverstandings.json`,
  and keeps an independent `jolpica:backoff` wait gate.

- **Reusable `ProgressIndicator` component and live plugin import/install/update progress.**
  - Added a reusable `ProgressIndicator` component (`frontend/src/app/components/progress_indicator.rs`,
    `frontend/scss/app/components/_progress_indicator.scss`) supporting determinate percentages, indeterminate
    activity bars, secondary transfer details, theme variants, size presets, and optional multi-step checklists.
  - Plugin file uploads (`PluginUpload`), marketplace installs (`MarketplaceView`), approvals, and plugin updates
    (`PluginsView`) now display live progress: browser multipart upload byte progress via `XMLHttpRequest`, throttled
    server download byte progress for marketplace packages, and correlated WebSocket `PluginImportProgress` phase
    updates (`Downloading`, `Extracting`, `Validating`, `Compiling`, `Installing`, `Reloading`) so large plugins such
    as Matchday visibly report WebAssembly compilation and reload progress instead of appearing frozen.

- **Schema-driven plugin forms support object arrays & dynamic maps, manual/scheduled plugin tasks in the Web UI, and
  consistent component/theme styling.**
  - `SchemaForm` (`frontend/src/app/components/plugins/schema_form.rs`) now renders arrays of structured or freeform
    objects (`FieldKind::ObjectList`, with add/remove/reorder controls and nested error routing) as well as dynamic
    map/untyped objects (`FieldKind::ObjectMap`, supporting scalar entries, tag-list entries, and JSON object editing),
    and supports searchable pickers from `x-options`, `examples`, and `x-host-options` (`inputs` / `targets`) while
    preserving custom freeform values (`x-options-custom`). Matchday uses these pickers for leagues, configured host
    inputs, and templates so **Plugins -> Settings** no longer requires memorizing codes or typing everything manually.
  - **Plugins** cards add a **Run now** trigger beside declared plugin tasks and surface the latest run status/summary;
    **Config -> Schedules** now lets administrators create and edit `PluginTask` schedules for any installed plugin task.
  - Replaced raw HTML controls in the plugin views with shared frontend components (`IconButton`, `RadioButtonGroup`
    with per-option disabling, `NumericRangeSlider`, and styled file picker controls), extended `PluginFrame` theme
    forwarding (`THEME_TOKENS`) to include tabset/table/toolbar/border tokens, and aligned Matchday's iframe UI stylesheet
    and empty-state hints with tuliprox's frontend components.
  - Plugin menu pages (`PluginMenuPage`) whose manifest declares `ui.config_section` now include a header **Config**
    button that switches via `<Panel>` to an inline View/Edit/Save settings panel (`PluginSettingsPanel`), using a
    read-only `SchemaForm` mode (`readonly`) so accordions and field help stay interactive in View mode.

- **Player plugin functions and sports events for players.** A plugin can export an rpc function with
  `audience: player`; players call it with their own token at `POST /api/v1/me/plugins/{id}/rpc/{method}` when their
  plan has the new player feature `plugin_rpc` (30 calls per minute per user and plugin). `GET /api/v1/me/capabilities`
  lists the callable functions in `plugin_rpc`. A function answers with managed channel references; the host replaces
  each one with the `virtual_id`, name and logo of that channel in the caller's own playlist (the group channel for a
  failover group) and removes the channels the caller's playlist does not carry. Input names and provider URLs never
  reach the player. Matchday uses it for `get-player-events`: cached events with status, score and the event, segment
  and team channels that show them, so a player app shows the right channel without its own matching.

- **Managed channels return failover keys, programmes and guide channels.** The additive `managed-channel-hooks-v1-1`
  contract (world `managed-channel-plugin-v1-1`, SDK trait `ManagedChannelHooksV1_1`) lets a plugin return a
  `failover-group` key per channel, EPG programmes and EPG-only guide channels. Channels with the same trimmed,
  ASCII-case-folded key form one failover group when the target enables `options.failover_groups.enabled`; the key is
  opaque, so alias and quality-word rules never rewrite it. Programmes attach by channel id (case-insensitive) to
  managed channels or to guide channels, and a guide channel appears in the target XMLTV only when a channel of the
  final playlist references its id. Real XMLTV/ICS data keeps precedence per input, and smart matching and
  `clear_invalid_epg_ids` keep managed ids that have plugin programmes. Snapshots are versioned (v1 still loads; v2
  carries programmes and guide channels), the limits are 10,000 channels, 200,000 programmes, 10,000 guide channels
  and 64 MiB per binding, and any validation failure keeps the previous last-good snapshot. A component exports v1 or
  v1.1, not both. With the additive `host-v1-2` import, such a plugin can also ask the host for a playlist update:
  `request-playlist-update(targets)` needs `playlist_write` and the managed-channels hook, accepts at most one request
  per plugin per 60 seconds (`rate-limited`), answers `busy` when a request is already queued and
  `unknown-target:<name>` for a target that does not exist, and returns the run id; an empty target list resolves to the
  plugin's own bindings. The SDK is 1.1.0 (`tuliprox-plugin-api`, `tuliprox-plugin-sdk`, `tuliprox-plugin-sdk-macros`),
  and existing 1.0 plugins keep loading. See
  [Managed Channels](docs/src/plugins/managed-channels.md#contract-v11-managed-channel-hooks-v1-1) and
  [Host API](docs/src/plugins/host-api.md#requesting-a-playlist-update-host-v1-2).

- **`playlist.loaded` batches carry their position in the input pass.** The additive
  `source-hooks-v1-1` contract (world `source-plugin-v1-1`, SDK trait `SourceHooksV1_1`) passes a
  `loaded-batch` record with a host-minted `pass` id, a 0-based `index` and the total `count` of
  calls for one input load. A pass is every call of one input load, its calls are sequential, and
  a call's KV writes commit at its end, so a plugin can replace a per-input inventory exactly once
  per pass. A component exports `source-hooks` or `source-hooks-v1-1`, not both; existing 1.0
  plugins keep receiving `on-playlist-loaded`. See
  [Host API](docs/src/plugins/host-api.md#playlist-loaded-batches-source-hooks-v1-1).

- **Bundled `matchday` plugin: sports event channels from provider streams.** The new integration plugin
  `plugins/integrations/matchday` keeps league schedules in its KV store, matches the live streams of the
  configured provider groups to those events, and returns one numbered channel per event with pregame, event and
  postgame guide programmes. Team mode publishes an EPG-only guide channel per configured team (e.g.
  `DetroitLions.nfl`) with its schedule and filler, optionally with a managed channel that carries the team's matched
  game streams inside the game window; a provider channel references the guide by its EPG id. The streams of an event
  fold into one channel (`fallback_streams: best_only`) or become failover-group members (`failover`, needs
  `failover_groups.enabled` on the target). A `refresh-schedules` task fetches yesterday, today and the next
  `days_ahead` days and asks the host for a playlist update when a lifecycle window opens or closes; the plugin covers
  leagues, sources, lifecycle, numbering, templates, filler and logos through the host image cache, and ships RPC
  exports (`get-events`, `get-match-report`, `get-channels`, `get-teams`, `list-aliases`, `set-alias`, `delete-alias`,
  `set-correction`, `delete-correction`), a Web-UI page and a source-editor tile. It needs tuliprox 3.3.214 or newer
  and is a port of [Teamarr](https://github.com/Pharaoh-Labs/teamarr) v2.27.0 (commit `5bf63b4`), Copyright (C)
  2025-2026 Pharaoh Labs and Teamarr contributors, licensed AGPL-3.0-only. While the plugin is installed, the
  dashboard **Credits** dialog shows this attribution with links to Teamarr and the plugin source. See
  [Matchday](docs/src/plugins/matchday.md).

- **OpenLigaDB provider for `matchday`.** League rows in `data/leagues.json` now name their provider (ESPN stays the
  default), and `matchday` adds OpenLigaDB (`https://api.openligadb.de`, no API key, data under ODbL) with two German
  soccer leagues: `ger.3` (3. Liga, shortcut `bl3`) and `ger.w.1` (Frauen-Bundesliga, shortcut `ffb1`). The refresh
  task sends one season request (`getmatchdata`) per OpenLigaDB league when a window day or a configured team's
  schedule is stale (up to two when the window crosses July 1), derives team schedules from the season payload with no
  extra request (treating unfinished matches 3 hours past kickoff as final), fetches team lists from
  `getavailableteams`, skips team stats/records (ESPN only), adds `openligadb_base_url`, and isolates rate-limit waits
  per provider (`espn:backoff` after a 429 or three consecutive 403 routes, and `openligadb:backoff` after a 429 or a
  single 403).

- **Plugin packages carry their license and notice files.** `bin/package-plugin.sh` adds `LICENSE`, `LICENSE.*`,
  `NOTICE`, `NOTICE.*` and `COPYING` from the plugin root to the `.tlpx`, and the host keeps every regular file of an
  installed package, so an AGPL plugin such as the bundled `matchday` integration ships its license text beside the
  binary. `bin/publish-plugins.sh` now publishes `plugins/integrations/*` beside `plugins/inputs/*`.

- **Xtream VOD catch-up (`options.epg_output.vod_catchup`).** Targets with an `xtream` output can offer catch-up
  replay from the target's VOD catalogue by mapping each XMLTV channel id to an archive window in days under
  `options.epg_output.vod_catchup`. Guide programmes with `<episode-num system="themoviedb.org">movie/<id></episode-num>`
  match the corresponding movie in the target's VOD catalogue (`get_live_streams`, `get_simple_data_table`, XMLTV
  `catchup-id`, `/timeshift`, and `timeshift.php`), while configured channels without a playable replay return `404` on
  timeshift instead of falling back to the provider archive. Movies from a disabled input, an input with `skip_vod`, or
  a disabled alias return `{}` on `get_vod_info` and `404` on movie streams, also on targets without `vod_catchup`. See
  [Use the VOD catalogue as an Xtream archive](docs/src/configuration/source.md#use-the-vod-catalogue-as-an-xtream-archive).

- **Vesper sync storage in the Player API.** With `player_features.vesper_sync: true` (default `false`, configurable on
  plans and users), playlist users can store end-to-end encrypted VesperTV sync blobs under `/api/v1/me/vesper-sync`
  (`{id}`, `{id}/device`, `{id}/devices`, `{id}/devices/{slot}`). `GET /api/v1/me/capabilities` advertises
  `vesper_sync` and, when enabled, `vesper_sync_path`. Blobs (`29` B to `4 MiB`) and sealed device labels are opaque
  to the server, with no device limit (`max: 0`), ETag compare-and-swap (`If-Match` / `If-None-Match`), write-token
  verification via `X-Vault-Token` (SHA-256), `X-Sync-Revoke: 1` (`410` on subsequent writes), 30-day device removal
  blocks (`403` with `X-Sync-Error: device-removed`), a per-user limit of `1200` requests per hour (`429`), idle devices
  dropped after 30 days plus up to 1 hour (hourly seen-time throttle) when a sync is loaded, a 2 GiB total blob
  storage cap (`507`), and a daily sweep removing expired syncs and orphan files. An active sync becomes eligible for
  expiry after 90 days without access plus up to 1 day (daily access-time throttle), and a reset sync after exactly 30
  days; eligible syncs are removed on access or by the next daily sweep. Sync directories live at
  `<storage_dir>/sync/<sha256(sync id)>/` and are shared across accounts that know the sync id.

- **XMLTV `episode-num` and `sub-title` pass through.** The XMLTV importer keeps every `<episode-num>` of a programme
  with its original `system` attribute and text, in source order, and the first `<sub-title>`. `xmltv.php` writes
  them back under the same programme, so clients can show season and episode numbers or use identifiers such as
  `themoviedb.org` `tv/1396`. Tuliprox does not interpret the numbering. EPG plugins get the fields through the new
  additive ABI 1.x interfaces `epg-transform-hooks-v1-1` and `epg-enrich-hooks-v1-1` (record `epg-programme-v1-1`,
  SDK traits `EpgTransformHooksV1_1` and `EpgEnrichHooksV1_1`) and can read, set or add them. Existing 1.0 plugins
  keep working unchanged; for them the host keeps the values on programmes whose channel, start and stop are
  unchanged. EPG data stored before the update loads unchanged and gets the fields with the next refresh.

- **Stalker VOD container extension sampling (opt-in).** A Stalker input can learn the real container of movies
  whose portal entry has none: with `options.container_extension_sampling.enabled: true`, a background run after a
  successful playlist update asks the portal's `create_link` for at most `max_calls_per_update` items (default 20,
  max 200), `min_interval_secs` apart (default 3), and stops after `stop_after_refusals` consecutive auth or rate
  refusals (default 2). Results are kept in a ledger per input and published before the configured
  `default_container_extension`. It never opens a media stream and is off by default, because every sample is a
  portal request.

- **Player playback id.** Players with the Player API can send `X-Tuliprox-Playback-Id` (or Apple's
  `X-Playback-Session-Id`) on stream requests. A new request of the same user with the same id replaces the old
  connection at once, so a reconnect after an abrupt drop no longer runs into the connection limit.

- **Reorder groups in the Playlist Explorer.** In a target view, users with `source.write` can drag groups into a new
  order (or use move up and move down) and save it. While dragging, the grabbed group follows the cursor, the other
  groups make room live, and the list scrolls at its edges; Escape restores the order. The order is stored in
  `source.yml` as the first group sort rule
  of the target cluster (`sequence` of the group names), so it stays config-first and takes effect with the next
  playlist update. A new group created by a target-scope bulk edit is placed below the selected group. Only block-style
  `sort` blocks are edited; other layouts answer `409` and stay unchanged. New endpoints:
  `GET`/`PUT /api/v1/playlist/group_order`.

- **Movie year in `get_vod_streams`.** The Xtream VOD list now carries `year` for a movie when the catalog knows
  it, so clients can tell an original from a same-title remake without requesting each movie's details. The input's
  own year wins (Xtream `year` in the list or in `get_vod_info`, media server and NFO `year`); otherwise the year of
  the release date is used; without either the key is omitted. The release date in `get_vod_info` is unchanged. The
  `year` filter field and the mapper's `item.year` use the same year.

- **Deduplicate movies and series by TMDB id.** `deduplicate.match_by` accepts `tmdb` and `tmdb_then_caption`.
  `tmdb` collapses movies and series with the same TMDB id inside one group and ignores everything else (live
  channels, episodes, items without an id). `tmdb_then_caption` uses the TMDB id when present and the caption
  otherwise, also inside one group, and skips episodes; remakes with the same title but different TMDB ids stay
  separate. `keep: best_quality` ranks by the caption. The existing `caption`, `name` and `title` modes are unchanged
  (per cluster across all groups).

- **One EPG download per URL and update.** Inputs that use the same EPG URL, source type, request method, headers
  and ICS size limit now share one download per playlist update; the other inputs receive a hard link (or a copy) of the file in their own cache
  directory. Parallel inputs wait for the running download instead of starting a second one. A failed download is
  retried by the next input.

- **Release year, rating and votes in mappings and filters.** The mapper DSL has the read-only fields `@year`,
  `@rating` and `@votes`, and Rhai mapping scripts read `item.year`, `item.rating` and `item.votes`. The filter DSL
  has the numeric field `Year` (`Year >= 2020`, `Year IS EMPTY`). The year is the first four-digit year
  (`1870`-`2100`) in the release date of a movie, series or episode; live channels and items without a usable date
  have no year. With `resolve_background: true` (the default), dates found by the background resolution arrive with
  the next update. Example in [Mapper DSL](docs/src/configuration/mapping-dsl.md): append the year in parentheses to titles
  without a year.

- **Documentation: fallback outgoing proxies with GOST.** The outgoing proxy section explains how to put a local
  GOST instance with several upstream SOCKS5 proxies in front of `proxy.url`, so a dead proxy is replaced by the
  next one. A proxy IP that the provider bans is not detected by this setup.

- **Xtream catch-up table from the local EPG.** `player_api.php?action=get_simple_data_table&stream_id=<virtual id>`
  now answers from the target's local EPG database instead of the provider, like `get_short_epg`. The listing starts
  at the oldest programme that ends inside the channel's archive window (`tv_archive_duration`, the longest playable
  member for a failover group), or at the current programme for a channel without archive. Every entry carries
  `now_playing` and `has_archive` (`1` for programmes that have ended inside the window). `limit` caps the entries
  (default 1000). Only a channel without `epg_channel_id` or a target without local EPG database still asks the provider; `start`/`end`
  apply only to that request. A channel that is missing in the local EPG gets an empty table.

- **Recording requests default to the player's own target.** A player-token client cannot learn its target name, so
  `source.target_id` in `POST /api/v1/recording/requests` and `source.target_name` in
  `POST /api/v1/recording/conflicts/preview` may now be empty or omitted; the server then uses the caller's own
  target, as the recording rule route already does. Web UI and admin callers still must send the target.

- **Live responses name their stream uid.** For users with Player API access, every direct live MPEG-TS response
  carries `X-Tuliprox-Stream-Uid`, the `uid` of this connection in `GET /api/v1/me/streams`. A player on a login shared
  by several devices stops or splits exactly its own stream with `DELETE /api/v1/me/streams/{uid}` or
  `POST /api/v1/me/streams/{uid}/split`. The header is exposed through CORS. HLS playlists carry none, because the
  connection exists only after the first segment.

- **Xtream account info and M3U playlists advertise the Player API base.** `player_api.php` returns
  `server_info.player_api_path` (`/<web_ui.path>`, or `/` without a path), and M3U playlist downloads (`get.php`,
  `apiget`, `m3u`) advertise the same value in the `X-Tuliprox-Player-Api-Path` response header and the `#EXTM3U` attribute
  `x-tuliprox-player-api="<path>"`, so a player that knows only the playlist host finds `/auth/token` and `/api/v1/me`.
  The value appears only when the Web UI and web authentication are enabled and the user's Player API is enabled.

- **Xtream account info also advertises the Player API base as a response header.** `player_api.php` account-info
  responses (no `action`, `action=get_account_info`, and the playlist error fallback) now carry the
  `X-Tuliprox-Player-Api-Path` response header with the same value and conditions as the M3U download, exposed through
  CORS. The header is the primary source; the `server_info.player_api_path` JSON field is deprecated, stays for a
  transition period, and will be removed in a later release.

- **Private recording rules for playlist users.** API users with `player_features.recording` at `private` or `shared`
  can use `GET`, `POST`, `PATCH`, and `DELETE /api/v1/recording/rules` with their player token, in the same place as
  their recordings. `read` lists own rules plus visible shared rules of the own target, `private` also manages own
  private rules, `shared` also manages own shared rules; foreign rules answer `403 recording_rule_not_owner` and the
  target of a rule is immutable. New rules are limited per user by `player_features.max_recording_rules` (default
  `10`, `> 0`, answered as `400 recording_rule_limit_exceeded`). Only `weekly_timeslot` rules can be created. Playlist
  users receive the redacted `UserRecordingRuleDto` shape: no `source.provider_id` or `source.input_name`, `own` marks
  the caller's rules, and `owner_id` appears only for own rules. The server derives `input_name` (a client value is
  ignored) and stores `target_id` as the resolved target name; administrator responses keep the full
  `RecordingRuleDto` shape. The rule scheduler re-checks the owner before each materialization and skips deleted,
  disabled, expired, or downgraded users without logging errors, and deleting a playlist user deletes their rules.
  MCP tools `me_list_rules` (read), `me_create_rule`, and `me_delete_rule` (write) mirror the routes.

- **Personal watch progress for playlist users.** With `player_features.watch_progress: true` a player stores the
  playback position per movie, episode, or recording through `GET|PUT|DELETE /api/v1/me/progress` and
  `GET|PUT|DELETE /api/v1/me/progress/{kind}/{item_id}`. An entry carries `position_secs`, optional `duration_secs`,
  `watched`, optional `series_id`, and `updated_at`; `watched` is set explicitly or automatically at 90 % of the
  duration, and an already watched entry stays watched while the position is at least 60 seconds. Omitted
  `duration_secs` and `series_id` keep the stored values, and a `PUT` for a user deleted in the meantime answers `401`.
  The list filters by `kind` and `watched` and clamps `limit` to `1..=200` (default `50`). Progress is stored per user
  as one JSON file next to the user settings, written atomically under the file lock, capped at 500 entries and 180
  days, and deleted with the user. No playlist lookup happens, so no other user's data can be read.

- **Personal player event stream.** With `player_features.event_stream: true` a client subscribes to
  `GET /api/v1/me/events`, a WebSocket that delivers JSON text frames: `connected`, `stream_ended` (`kicked`,
  `preempted`, or `stopped` when the caller ends it with `DELETE /api/v1/me/streams/{uid}`),
  `failover_member_switched` (only for an own active stream and with `source_switch`), `recording_finished`
  (`completed` or `failed`, own or visible shared recordings), `connection_denied`, `resync_required` on broadcast lag,
  and `error`. Authentication is the Bearer token on the upgrade or a first `{"type":"auth","token":"..."}` text frame
  within 5 seconds; tokens in the query string are not accepted. At most four sockets per user are open at once, the
  server pings every 30 seconds, features are re-evaluated per event, and losing the feature closes the socket with
  `1008`.

- **Joinable shared streams across targets.** `GET /api/v1/me/streams/joinable` now also lists compatible single-source
  streams started by other targets when the caller's target publishes the same provider item (same input and upstream
  URL) and shares the protocol. Returned fields (`virtual_id`, `title`, `logo`, `category`) always come from the
  caller's target; foreign target names, provider ids, and virtual ids are never exposed, and group streams of foreign
  targets are not listed. Playback is unchanged and joins through the same provider URL key. The feature stays behind
  `player_features.joinable_streams`.

- **Split an own shared stream into a dedicated connection.** `POST /api/v1/me/streams/{uid}/split` (gate
  `player_features.source_switch`) answers `{"reconnect_required":true,"url":"/live/<user>/<pass>/<vid>.ts?dedicated=1"}`
  for an own shared live MPEG-TS stream with more than one viewer. A target without an Xtream output returns the M3U
  stream route `/m3u-stream/live/<user>/<pass>/<vid>.ts?dedicated=1` instead. Catch-up, VOD, series, HLS, and DASH
  answer `409 split_unsupported_protocol`; non-shared or single-viewer streams `409 stream_not_shared`; a second split
  within two seconds `429 switch_cooldown`, and so does a failover member switch within two seconds after a split.
  Switch-after-switch uses the same driver cooldown as the admin switch route. No capacity is pre-reserved: the client
  closes the old connection and opens the returned URL, where
  `dedicated=1` skips the shared join only for users with `source_switch`. The new capability field `stream_split`
  mirrors `source_switch`, and the MCP tool `me_split_stream` wraps the route and replaces the password in the returned
  URL with `***`.

- **Recordings appear as an Xtream VOD category for playlist users.** A playlist user whose effective
  `player_features.recording` is `read`, `private` or `shared` sees one extra `Recordings` category
  (`category_id` `2000000000`) in `get_vod_categories`, can list their completed recordings with
  `get_vod_streams` (all entries or filtered by that category), fetch them through `get_vod_info`, and play them
  through `/movie/{user}/{pass}/{stream_id}.{ext}` with HTTP Range and clip support. Visibility follows the
  existing snapshot rule (own private, shared within target and content filter). Stream ids are persisted per
  recording from `1000000000` and never reused; a playlist item with the same id always wins. Playback runs
  through the local-file admission, so it counts against `max_connections` but requests no provider connection.
  Users without the feature see no category and no extra entries.

- **`/me` failover member lists carry a redacted `health` object per member** (state, resolution, video_codec,
  bitrate_kbps, qos_24h, qos_7d, retry_after_secs).

- **Player & Integration API specification.** A developer guide (`docs/src/player-api.md`) and an OpenAPI 3.1 file
  (`docs/src/api/tuliprox-integration-api.openapi.yaml`) describe every interface a third-party player or integration can
  use: authentication, the `/api/v1/me` Player API, the user bouquet API, recordings with media playback and the
  WebSocket snapshot, MCP player tools, Xtream/M3U/HLS playback and the diagnostic response headers, with request and
  response examples.

- **Dedicated Player API (`/api/v1/me`) for playlist users.** Playlist proxy API users (`api_proxy.yml`) can use personal
  Bearer tokens obtained via `POST /auth/token` with their Xtream credentials to control playback and discover stream state
  directly from external player apps:
  - `GET /api/v1/me/capabilities`: reports effective plan features, permissions, quotas, connection counts, active streams,
    and supported source-switch protocols (`ts`, `hls`).
  - `GET /api/v1/me/streams`: lists all active playback streams owned by the caller (`uid`, `virtual_id`, `group_virtual_id`,
    `member_vid`, `title`, `item_type`, `protocol`, `shared`, `session_active`, `started_at`, `user_agent`, `session_token`).
  - `DELETE /api/v1/me/streams/{uid}`: stops an own stream on another device and frees the user connection slot immediately
    (`204 No Content`). HLS sessions terminate via transition guard and reject subsequent segment polls.
  - `GET /api/v1/me/channels/{vid}/failover-members`: redacted member list (`UserFailoverMembersDto`) for a failover group
    channel of the user's target before playback starts.
  - `GET /api/v1/me/streams/{uid}/failover-members`: redacted member list for a running group stream of the caller.
  - `POST /api/v1/me/streams/{uid}/failover-switch`: manually switches an active MPEG-TS or live HLS group stream to a target
    member. Synchronous response (`200 OK`) after binding is published; HLS clients observe the switch on the next manifest
    poll via discontinuity.
  - `GET /api/v1/me/streams/joinable`: lists running shared streams on the caller's target that can be joined without consuming
    an extra provider connection.
  - `GET /api/v1/me/channels`: searches visible live channels in the user's playlist, filtered by user content rules.
  - `GET /api/v1/me/epg`: retrieves programme guide listings for a visible channel in a time window with the caller's EPG
    timeshift applied.
  All `/me` player routes enforce user scoping and require Player API access enabled (`web_ui.player_api_enabled: true`
  in config.yml and user effective `player_features.api_enabled: true`, which default to their
  respective Web UI switches).

- **Player API switches independent of the Web UI.** Player API routes (`/api/v1/me/*`, MCP
  player tools) can now be enabled independently of Web UI access via `player_api_enabled` in `web_ui` configuration
  and `player_features.api_enabled` per plan or user in `api_proxy.yml`. When unset, each switch inherits from its
  Web UI counterpart (`user_ui_enabled` and `ui_enabled`), allowing headless player-only users (`ui_enabled: false`,
  `player_features.api_enabled: true`) without access to Web UI management routes.

- **Diagnostic fallback headers, cache control, and CORS exposure.** Stream responses that serve fallback video or rejection
  slates now carry `X-Tuliprox-Fallback: <reason>` (`channel_unavailable`, `user_connections_exhausted`,
  `provider_connections_exhausted`, `low_priority_preempted`, `user_account_expired`, `provisioning`,
  `hls_session_or_lease_expired`, `maintenance`) and `Cache-Control: no-store`. Both `X-Tuliprox-Fallback` and
  `X-Tuliprox-Rejection` are exposed to browser clients via `Access-Control-Expose-Headers`. For HLS, terminal responses and
  fallback manifests carry the headers on every poll.

- **Configurable `player_features` per plan and user.** Plans and users in `api_proxy.yml` configure player features, with user
  credentials overriding plan settings field-by-field:
  - `api_enabled`: enables access to Player API routes (`/api/v1/me/*`, MCP player tools) independently of Web UI access.
  - `source_switch`: enables failover group member queries and manual source switching.
  - `joinable_streams`: enables listing running shared streams.
  - `recording`: granular DVR permission level (`none`, `read`, `private`, `shared`).
  - `recording_quota`: optional private recording quota (> 0, accepts human-readable sizes like `20GB` or `500MB`).
  - `max_concurrent_recordings`: optional limit on overlapping concurrent recordings (> 0).
  - `free_shared_joins`: allows joining active shared streams even when the user's connection limit is reached.
  - `max_free_shared_joins`: maximum concurrent free shared stream connections (> 0).

- **Personal DVR for proxy API users and new `recording.share` permission.** API proxy users can record live TV and VOD/series
  through the existing DVR subsystem:
  - Four capability tiers: `none` (no access), `read` (read/playback/download visible recordings), `private` (create and manage
    own private recordings), `shared` (create shared recordings).
  - Permissions are calculated dynamically from `player_features` without reissuing JWT tokens.
  - New permission bit `recording.share` governs creating shared recordings, separating shared creation from `recording.create`.
  - Quota resolution order: `video.recording.quota.per_user["api:<user>"]` -> `player_features.recording_quota` ->
    `video.recording.quota.default_private`. Shared recordings draw from `quota.shared`. DVR quotas accept human-readable sizes like `20GB` or `500MB`.
  - Overlapping concurrent recordings are bounded by `max_concurrent_recordings` during the padded recording window. Attached
    entries and clips do not consume additional provider slots and do not count toward concurrency limits.
  - Shared recording visibility: API users only see shared recordings whose source target matches their own target and whose
    channel passes their content filter (fail-closed).
  - Recording identity is derived from the medium rather than the request, enabling deduplication across users: live captures
    key on provider stream identity and padded start/end timestamps (or target + group VID for failover groups); VOD and series
    episodes key on item identity without time.
  - Editing padding or time window on an entry attached to a shared materialization automatically splits the entry into a
    separate new recording.

- **Free shared joins.** Users with `player_features.free_shared_joins: true` can join already-running shared live streams even
  when their connection limit (`max_connections`) is exhausted, up to `max_free_shared_joins`. When all paying viewers leave, the
  free join converts into a regular connection if a user slot is available, or gracefully disconnects with a fallback.

- **Recordings over running shared streams.** When scheduled live recordings start on a channel already streaming as a live
  shared stream (MPEG-TS), the recording worker joins the stream as a subscriber (`join_shared=1`) instead of allocating an
  extra provider connection. If the stream ends before recording starts, it transparently falls back to an own provider slot
  (`503 channel_unavailable` triggers slot acquisition). Recording subscribers are exempt from idle and max-duration timeouts.
  The shared stream elevates its effective priority to the recording priority during the capture window, then reverts to viewer
  priority. Joining shared playback is skipped when custom recording headers differ from playback headers.

- **Clips from enclosing live recordings (MPEG-TS) and compaction.** When a requested live recording falls completely within the
  time window of an existing MPEG-TS recording of the same source, it is captured as a virtual clip referencing the same underlying
  materialization. The recorder writes a 1-second cadence index (`.tuliprox-recording.idx`), and clip streaming/downloads serve
  prepended PAT/PMT packets and exact byte ranges. Quota is charged only for the clip's byte size. When the full recording is
  deleted and only clips remain, background compaction copies the active clip byte ranges into a new compacted file and updates
  offsets atomically.

- **Player AI tools for MCP (`mcp.player_tools`).** The Model Context Protocol server can expose player-facing tools to playlist
  users with `mcp.player_tools: read | write` (default `off`). API users authenticate via Bearer token and see only player tools
  matching their effective features (`me_capabilities`, `me_search_channels`, `me_get_epg`, `me_list_streams`, `me_stop_stream`,
  `me_list_sources`, `me_switch_source`, `me_list_joinable`, `me_list_recordings`, `me_record_program`, `me_cancel_recording`,
  `me_delete_recording`, `me_recording_conflicts`). Admin tools are completely hidden from API users. Protocol `initialize`
  returns role-scoped instructions: admin workflow guidance for administrators and player tool instructions for playlist API users.

- **HLS origin telemetry timing split and diagnosis.** Shared HLS origin fetch telemetry splits segment body duration
  into origin wait and consumer wait, marks real manifest response headers, and reports delivery mode (`cache` or
  `direct`). Aggregate snapshots gain transfer-quality percentiles (`headers_ms_p50`, `headers_ms_p95`,
  `body_origin_wait_ms_p95`, `body_consumer_wait_ms_p95`) and a per-input `diagnosis` block that counts samples under
  discrete causes (`ok`, `remote_http_error`, `origin_unreachable`, `origin_slow`, `local_slow`, `downstream_slow`,
  `unknown`, `cancelled`). See [Shared HLS Origin Telemetry](docs/src/operator/hls-origin-telemetry.md).

- **Plugins can provide a media library (`media-provider-v1-1`).** A new additive ABI interface lets a `type: plugin`
  input deliver movies, series, seasons and episodes with metadata (hook `media.fetch`, world `media-input-plugin`).
  The host maps them with the same mapper and storage as the Plex, Emby, Jellyfin and Silo inputs, so plugin series
  get the full series tree. The catalog is fetched page by page (`next-cursor`) and published only when complete.
  The host bounds each page with a deadline, caps items, strings and lists, and drops repeated cursors, duplicate
  ids and dangling references. A plugin may export either `input-provider` or `media-provider-v1-1`, not both. ABI
  1.0.0 interfaces are unchanged.
  - **Playback and artwork:** plugin items play through the host proxy like Jellyfin items. The host calls
    `resolve-stream` (with the client's `Range`) or `resolve-image` and proxies the returned target; `206`/`416` pass
    through, and the plugin's upstream headers never reach the client. Each call has its own deadline
    (`resources.resolve_ms`, default 5 s, max 30 s). Targets must be `http`/`https`, headers are capped and
    denylisted, and results with `ttl-secs` are cached for at most one hour. A failing plugin fails only that request.
  - **Update context:** `fetch-catalog` now receives the real `refresh` flag of the update and the time of the last
    successful update (`last-success-at`, `none` on the first run), and the host reports progress per page.
  - **Images with headers:** the new additive `host-v1-1` interface offers `cache-image-with-headers` for image
    servers that need authentication. Plugins without the import keep loading unchanged.
  - **Stored catalogs everywhere:** the playlist explorer, the REST/MCP playlist readers and the Xtream info routes
    treat a plugin media input like a built-in media-server input.
  - **Resolution caching by Range:** stream resolution cache keys distinguish client byte ranges, preventing stale
    responses across seeks.
  - **Comprehensive secret scrubbing:** guest log lines during catalog fetching and stream or image resolution redact
    input credentials, secret options, and form fields marked `writeOnly`.
  - **Header-hashed image cache:** `cache-image-with-headers` distinguishes cached images by request headers using a
    SHA-256 digest without exposing secrets in cache keys.
  - **Fail-closed input form masking:** when a plugin's form schema is unavailable, every `plugin_config` value
    except `${env:VAR}` references is shown masked. Saving a masked value without a stored value to restore is
    refused with `400`.

  See [Connecting a Media Server as a Plugin](docs/src/plugins/media-server-plugins.md).

- **Plugin input forms: secrets and dynamic options.** Fields marked `writeOnly: true` in a plugin's input form are
  shown as `********` by the Web UI and the config API, and saving the masked value keeps the stored secret.
  `${env:VAR}` references stay visible, and a literal secret logs a warning. A string field with
  `x-options-rpc: <export>` becomes a select filled by the plugin (a `kind: read`, `input_scoped` export; at most
  1000 options), with a refresh button and a text fallback. While an unsaved input is edited, the form sends its
  values as `input_draft`; this needs the permission to edit sources, and stored secrets are only filled in while
  the draft's URL matches the stored one. See [Settings, Secrets & Config Extensions](docs/src/plugins/settings.md).

- **Plugin MCP tools: annotations, output schemas and input context.** `ui.rpc_exports[]` accepts `destructive`
  (write exports only), `output_schema` and `input_scoped`.
  - **Annotations:** plugin tools get `destructiveHint` from the manifest.
  - **Output schema:** it is listed as `outputSchema`, and a result that matches it is returned as
    `structuredContent`. A result that does not match is a tool error.
  - **Input context:** an `input_scoped` tool takes a required `input` (the plugin's configured inputs). The guest
    then receives `{"args", "input"}`, where `input` holds name, url, credentials and options. The input's secrets
    are scrubbed from the result and from the guest's log lines of that call. The UI rpc route accepts `input` the
    same way.
  - **Paging:** the SDK adds `page::Page<T>` for the `limit`/`cursor`/`next_cursor` convention.

  See [MCP](docs/src/operator/mcp.md).

- **Media-server REST routes and MCP tools.** `GET /api/v1/media-server/{input}/libraries` lists the libraries a
  Plex, Emby, Jellyfin or Silo input can see, with a `selected` flag, even when the configured selection is stale.
  `GET /api/v1/media-server/{input}/status` checks the connection, and `POST /api/v1/media-server/{input}/refresh`
  queues a `normal` or `refresh` update of that input. All answers are redacted, and calls to the server are bounded
  to 15 seconds (`504`). The MCP server offers them as `list_media_server_libraries`, `get_media_server_status` and
  `refresh_media_server_input`, and `query_playlist_items` / `list_playlist_sources` now cover the stored catalog of
  media-server inputs (`video`, `series`). See [MCP](docs/src/operator/mcp.md) and the
  [REST API cookbook](docs/src/rest-api-cookbook.md).

- **MCP tool results carry `structuredContent` and fuller annotations.** A successful tool result whose body is a
  complete JSON object is also returned as `structuredContent`; truncated results stay text only. Built-in tools
  declare `openWorldHint: false`, and the built-in write tools declare `destructiveHint: false`, so MCP clients no
  longer treat `update_playlists` and `update_geoip` as destructive. See [MCP](docs/src/operator/mcp.md).

- **Silo media server input (`type: silo`).** Import movie and TV libraries directly from the Silo media server
  via its Jellyfin compatibility listener. Includes automatic user resolution via `GET /Users/Me` for API key
  authentication, automatic series season synthesis from episode metadata when upstream season listings are omitted,
  clear error feedback when pointed at Silo's web interface port instead of the compatibility port, and support
  for direct playback redirects. See [Media server inputs](docs/src/configuration/source.md#27-media-server-inputs-plex-emby-jellyfin-silo).

- **Unified media server block in the source editor.** The source editor now provides a single **Media server**
  input block instead of separate blocks per server type. A flavor selector chooses between Jellyfin, Emby, Plex,
  and Silo, showing only the parameters relevant to the selected server and clearing unused fields on switch while
  keeping existing input configurations intact on save.

- **Live HLS failover groups switch members while playing.** A running live HLS group stream now moves to the next
  member when the bound member fails: two hard manifest refresh failures, a segment or initialization map that still
  fails after its retries (`404`, `410`, `5xx`, transport), a stall, or (shared cache only) segments that arrive slower
  than `failover.slow_source_pct` of real time. The player keeps its playlist URL; the playlist continues its media
  sequence and marks the boundary with `EXT-X-DISCONTINUITY`. The existing `failover` limits apply
  (`same_source_retries`, `stable_after_secs`, `max_outage_secs`, `max_switches`); there is no switch back to a
  higher-priority member during playback. With the shared HLS cache, all viewers of a live group channel share one
  origin session and switch together; without it, each player session switches on its own with a rebased media
  sequence.

- **Smart Match resolves channels by their channel number, not only by name.** A guide channel that publishes
  `<lcn>` now matches the playlist channel stating the same number. The number is read from the tuner stream URL
  (`.../auto/v5.2`) — not from a title, and not from `chno`, which the numbering stage fills with the output position.
  This fixes HDHomeRun lineups, whose M3U carries no `tvg-id` and whose sub-channels (`5.1`, `5.2`, `5.3`) often share
  one display name: name matching had to reject all of them as ambiguous.
  A number claimed by two guide channels still resolves to neither. The number only fills a gap: a valid existing
  `tvg-id` and an exact name match keep precedence, while the number outranks a fuzzy name match. Inputs without
  channel numbers behave exactly as before. Debug logging adds a `Smart EPG channel numbers` line with the resolved and
  ambiguous counts. See [Smart Match](docs/src/configuration/source.md#how-smart-matching-works).

- **youtube-input supports yt-dlp as an optional stream resolver.** The plugin can now resolve playable YouTube streams
  using a user-provided `yt-dlp` executable instead of Invidious. The input form selects the resolver (`invidious` or
  `yt-dlp`) and accepts an optional `ytdlp_path` (defaulting to `/app/bin/yt-dlp` then `PATH`). Invidious instances are
  optional when `yt-dlp` is selected, and all cache-missing videos in a fetch are resolved in a single batch process.
  The plugin manifest declares the `process` capability.

- **Official plugin packages are published as GitHub Releases.** Built `.tlpx` files are no longer stored in the
  source repository. A CI workflow builds every new plugin version and publishes it as the release
  `plugin-<id>-v<version>`; published versions are never replaced and stay installable for older Tuliprox versions. The
  catalog is generated from the plugin manifests and every published version, and is served from a URL that never
  changes: `https://github.com/euzu/tuliprox/releases/download/plugin-marketplace/marketplace.json`. This is the new
  default marketplace source. A `config.yml` that names the old raw URL keeps working with the plugin versions it
  already lists; switch to the new URL to get new plugin versions. See
  [Publishing to a Marketplace](docs/src/plugins/marketplace-publishing.md#the-official-tuliprox-catalog).

- **Resizable panes in the Web UI.** The new `SplitPane` component splits an area horizontally or vertically with a
  divider that is dragged with the mouse or moved with the arrow keys; the size is remembered per browser. The
  failover groups editor uses it for the group list / detail split and shows the groups and the candidate panel as
  separate tabs. Its group search uses the common search field with regular expression support, the group filter is a
  select, and the candidate panel picks its target group in a field whose list has the common search field. The candidate search takes a regular
  expression as well (`regex=true` on `GET /api/v1/failover/candidates`). The `Select` component gained a `searchable`
  option for long lists. The EPG group list uses `SplitPane` too and replaces the former shrink panel; its remembered
  width is kept.

- **Failover groups with stream failover.** A target with `options.failover_groups.enabled` collapses equal live
  channels from several inputs (matched by caption, name, title or EPG id) into one channel. A start picks the best
  member by QoS history, probed quality and free provider capacity and moves on to the next member when one fails.
  While a client watches an MPEG-TS stream, a member that ends, fails, stops sending data or is too slow is replaced
  underneath the open response, spliced at PAT/PMT and a keyframe; this works for direct and shared streams. Failing
  members and inputs are paused for a while, and an outage limit and a switch limit bound the switching. The settings
  live once in `config.yml` (`failover_groups`, Web UI: Settings → Failover groups); a target turns the feature on and
  can override matching, source order, grace and failover on its own Failover groups page. Off by default. Active
  streams show the group name and active member (title, input, provider) in the Active Streams dashboard, and admins
  can manually switch the active stream to another member via row actions. Catch-up and timeshift (Xtream, M3U and
  HLS) on a group channel use the archive-capable members that cover the requested time, whatever their position in
  the group, with start failover to the next archive member; the group channel advertises the archive of its members.
  Channels the mapper copies into other groups (`add_favourite`, `ctx.favourite`) are grouped once and the copies
  become copies of the group channel. A group channel gets its channel number from the target's numbering, not from a
  member's provider number, so it follows the target sort order; a locked number or name of the first member stays on
  the group channel. See [Failover Groups & Stream Failover](docs/src/configuration/failover-groups.md).

- **Failover groups editor and failover files.** Automatic failover groups can be corrected and your own groups can
  be created, either on the new Web UI page **Failover groups** (sidebar → Playlist) or by editing YAML files. The
  files only hold deviations from the automatic result (corrections of automatic groups, manual groups, excluded
  channels), so automatic grouping keeps working and channels that appear later are still grouped; the `.db` files
  stay derived data. One `failover.yml` or a `failover.d/` directory with any number of `.yml` / `.yaml` files holds
  any number of targets, each target in exactly one file. With `config_hot_reload: true` changes are picked up
  without a restart, an invalid change keeps the previous state, order and policy changes take effect immediately
  (also a new first member, the playlist entry refreshes with the next update) and structural changes wait for a
  playlist update. The editor offers a group list with filters, member order by
  drag and drop, a candidate panel, a preview of unsaved changes, save and save & apply, a conflict dialog when the
  file changed elsewhere, member health columns and a problems view for outdated corrections, inactive manual
  groups, conflicting or unresolved channels and sections of unknown targets or of targets with failover groups
  disabled (with "Assign to target…"), a hint with a marker in the group list while the name and logo of a playlist
  entry wait for the next update, and a refresh when a playlist update of the open target finishes (the WebSocket
  `PlaylistUpdateResponse` frame carries the processed `targets`). Deep links
  come from the source editor target block and the playlist explorer context menu. Saving from the Web UI rewrites
  the owning file, comments and formatting of that file are lost. New REST routes below `/api/v1/failover/` and the
  event `failover.overrides_changed` serve the editor. See
  [Corrections and own groups](docs/src/configuration/failover-groups.md#corrections-and-own-groups-failover-files)
  and the [REST API Cookbook](docs/src/rest-api-cookbook.md#failover-groups-editor).
- **Notification templates can format numbers and sizes.** Two Handlebars helpers join `json_escape`:
  `{{bytes disk.free_bytes}}` renders a byte count as `45.30 GB`, and `{{round disk.percent}}` (or
  `{{round disk.percent decimals=1}}`) rounds a number. A custom `system.disk.alert` template can now match the
  built-in disk alert text. The disk alert docs now list the real `disk.*` variables and the `system.disk.alert`
  template key.

- **The local library follows symlinks.** Media linked into a scan directory from another drive or a cloud mount
  (rclone, NFS, SMB) is now scanned and streamed. Symlinked files and directories are followed; directory loops are
  detected, so every directory is scanned once. A dangling link, for example on an offline mount, is logged and
  skipped; a target rebuild stops instead, so an offline mount never drops catalog entries. Symlinks that already
  exist in scan directories are picked up on the next scan; disable it per scan directory with
  `follow_symlinks: false`. When scan directories are nested, the innermost one decides.

- **Playlist stats show the full EPG source URL.** Each row in the EPG coverage source list now shows the configured
  source URL below its short label, so sources on the same host are distinguishable. The URL is masked according to
  `sanitize_sensitive_info`. The **Plugins** sidebar entry moved into the **Settings** group.

- **Built-in messaging channels are back; notifier plugins are examples only.** Telegram, Discord, Slack, Gotify, ntfy,
  Pushover, REST webhooks and local commands are built into the server again. Configure them under `messaging` in the
  Web UI or in `config.yml`, with Handlebars templates, secret masking and routing, as before the plugin system. A plugin
  can still be a notification channel (`notifications` capability). The notifier plugins no longer ship as products:
  they live under `plugins/examples/<id>` as source examples, they are not in the marketplace and not in the Docker
  image, and `make plugin-examples` builds them. The official catalog moved to `plugins/marketplace.json`; the default
  source URL is now `https://raw.githubusercontent.com/euzu/tuliprox/refs/heads/develop/plugins/marketplace.json`. A
  config that names the old root URL explicitly must be updated. The catalog lists only `youtube-input`. The SDK
  `notify` module (`tuliprox_plugin_sdk::notify`) stays for plugin authors. See [Plugins](docs/src/plugins/overview.md).

- **The plugin SDK has its own version.** `tuliprox-plugin-api`, `tuliprox-plugin-sdk` and `tuliprox-plugin-sdk-macros`
  are versioned 1.x as the plugin contract instead of following the tuliprox release, so a plugin's `Cargo.lock` stays
  valid across tuliprox updates and `cargo build --locked` no longer breaks after a release. The three crates share
  one version: `make plugin-sdk-version VERSION=x.y.z` bumps all of them together and refreshes the plugin lock files.
- **Source editor: one sidebar tile per input and output plugin.** Every enabled plugin that provides inputs
  (`input.fetch`) or renders outputs (`output.render`) now has its own tile in the source editor sidebar, titled with
  the plugin's name, in place of the single generic **Plugin** tile. Dropping it adds a block that already names the
  plugin, so its form opens with the plugin's fields. A plugin block shows the plugin's name on the canvas, and a block
  whose plugin is not chosen, not installed, disabled, failed or no longer a provider gets a red badge saying why.
  Plugins can set the tile's title, icon and tooltip, translated or not, with the new optional manifest entries
  `ui.input_tile` / `ui.output_tile` (see `docs/src/plugins/settings.md#source-editor-tiles`). `youtube-input` uses
  it. `GET /api/v1/plugins/ui` now lists every provider, also one without a `ui:` part, with its resolved
  `inputTile` / `outputTile`.

- **`youtube-input` plugin: Ingest YouTube channels, playlists, and live streams as playlist channels.**
  The `youtube-input` plugin (`plugins/inputs/youtube-input`) provides an input source (`type: plugin`) that discovers
  YouTube videos via lightweight Atom feeds and resolves streams using standard Invidious REST endpoints with instance
  failover, accurate live status extraction, and automatic stream URL caching in the plugin's KV store.

- **Plugin categories: filter and search the Marketplace by what a plugin does.** A plugin declares its kind in its
  manifest (`category: notifier`; one lowercase id, optional), the Plugin Manager shows it as a badge, and the Marketplace
  replaces the category dropdown with chips: `All` and every category of the current search with its count (`Notifiers (6)`).
  Choosing a category keeps the other chips, and the counts follow the search and the source. The ids the Web UI knows are
  `notifier`, `playlist`, `epg`, `metadata`, `input`, `output`, `stream`, `automation` and `monitoring`, each with a name in
  English, Russian, Spanish and Arabic; any other valid id is shown with its words capitalised. Catalog categories are now
  normalised (lower case, separators become `-`), so `EPG`, `epg` and `Live TV` / `live_tv` are one filter each instead of
  separate entries. The search now takes several words, all of which must start a word in the id, name, description, author or
  category, in any order (`live` finds the category `live-tv`, not "delivers"), and it applies a moment after the last keystroke.
  The in-repository plugins and examples declare their category.
  API: `GET /api/v1/plugins/marketplace` returns `categories` as `[{id, count}]` and a `total` (it was a list of names),
  and `GET /api/v1/plugins` rows carry `category`. See [Publishing a Marketplace](docs/src/plugins/marketplace-publishing.md#categories).

- **Notification events carry their detail as neutral `sections`.** A playlist update lists its sources, targets and
  errors, and a watch change its groups, as blocks of plain-text lines (`heading`, `lines`) built once by the host. They
  are in the `payload` of every plugin notification and in every template as `event.sections`, so any channel or plugin
  can lay them out in its own format; `body` stays the complete plain-text fallback and an event with no detail has no
  `sections` key.

- **Plugins can run local programs: the `process` capability.** A new host function, `run-process`
  (SDK: `tuliprox_plugin_sdk::process`), starts a program on the server and waits for it. It is the one capability that
  leaves the sandbox, so it has its own entry in the admin's review ("Run local programs: ... Grant it only to a plugin you
  would trust with a shell"). The program is started directly, never through a shell, with an empty environment except
  `PATH` and what the plugin passes; input is at most 1 MiB, stdout and stderr are each cut to 64 KiB, the wait is 1 to 300
  seconds and then the child is killed (on Unix with its whole process group, background jobs included), and every run
  is logged by program name. See
  [Running programs](docs/src/plugins/security.md#running-programs).

- **Manual item overrides and a redesigned Playlist Explorer.** Single playlist items can now be corrected without a
  mapper script: an override file per input (`overrides/input/<name>.yml`) or per target
  (`overrides/target/<name>.yml`, keyed by `inputs:`) stores field changes for individual live channels, movies and
  series, keyed by a stable item id. Per field, an absent key keeps the provider value, a value replaces it and
  `null` clears it; `name`, `title` and `group` can be set or kept but not cleared, and the allowed fields and their
  validation depend on the item kind (`chno` 1-999999 and an EPG id only for live items, `tmdb`, `release_date`
  (`YYYY-MM-DD`) and a 0-10 `rating` only for video and series, logos must be `http(s)` URLs). Input overrides apply
  in every target that uses the input, target overrides in one target only and win field by field. Both are applied
  before the target pipeline, so filters and renames see the edited values, and target override fields are re-applied
  after every later stage (VOD/series resolution, EPG assignment, mapping, curation, appearance merge, sorting,
  channel-number and counter assignment), so no later rule can undo them. Items are identified by their provider id,
  which stays valid across alias accounts of the same panel; M3U items without a usable id use
  `urlhash-v1:<blake3>` over a canonical URL with scheme, host, port and credentials removed. Override files carry a
  content revision and every write is an optimistic, atomic replace, so a stale save answers `409` instead of
  overwriting a concurrent edit; malformed or unsupported files are skipped and never rewritten. Edits apply on the
  next playlist update, and `storage_dir/override_status.json` tracks which revision each target's last successful
  run applied, so a pending edit is reported per target. New endpoints: `GET`/`POST /api/v1/playlist/overrides`,
  `GET /api/v1/playlist/overrides/item` (provider, input override, target override and processed record of one item),
  `GET /api/v1/playlist/overrides/orphans` (entries classified `active`/`orphaned`/`unknown`, plus orphaned files) and
  `POST /api/v1/playlist/overrides/discard`; `GET /api/v1/playlist/items` gained the `override_id` field, and
  `GET /api/v1/playlist/epg/search` suggests EPG channel ids. The same feature is available over MCP with
  `get_overrides`, `get_override_item`, `save_overrides`, `discard_overrides`, `list_override_orphans` and
  `search_epg_ids`. The Playlist Explorer was redesigned around it: Live list and VOD/Series poster grids with
  per-cluster sorting defaults, EPG states per live item, the virtual groups `Without EPG` and `Edited`, provider-id
  search, a detail panel that edits fields for the input (all targets) or for the selected target only with
  per-field provenance, bulk edit, an EPG id picker, image preview and an override cleanup view. New theme tokens
  `--theme-palette-explorer-*` / `--theme-brand-explorer-*` style it in every theme. See
  [Playlist Item Overrides & Playlist Explorer](docs/src/configuration/playlist-overrides.md).

- **Theme `vibrant-elegance` is selectable.** Its stylesheet existed but was never included, so the theme could not
  be chosen; it is now part of the theme picker.

- **Playlist target analytics and stats view.** A new Web UI page "Playlist > Stats" (directly below "Update",
  requiring `playlist.read`) displays per-target statistics computed on every playlist update:
  live channel, movie, series, and resolved episode counts alongside group and category totals, catch-up channels
  with maximum archive duration, input-versus-output kept ratios per cluster, top live groups, and comprehensive EPG
  coverage. The EPG panel shows mapped versus unmapped live channels, guide horizon window (duration and end date),
  per-source EPG fetch status (label, type, guide days, last success/failure timestamps, mapped count, status badge),
  missing EPG counts by group, and a CSV export for unmapped live channels. An "All targets" summary table highlights
  target status (`OK`, `EPG stale`, `Error`, or `No data`). Each target stores its metrics in `analytics.json` and
  unmapped channels in `analytics_unmapped.csv`, while input `status.json` records per-source EPG fetch history
  (source label only, credentials never stored). Endpoints `GET /api/v1/playlist/analytics` and
  `GET /api/v1/playlist/analytics/{target_id}/unmapped.csv` expose this data via the REST API. Episodes are counted
  only when resolved during the update; partially resolved series show a lower bound such as "16+",
  and without any resolved series the value is displayed as "—".

- **Mapper rules can be written in Rhai.** A mapper entry accepts an optional `type`: `dsl` (default, the existing
  mapper language) or `rhai`. Rhai rules receive the channel as `item` (`item.group = "News"`, `item.chno = 42`,
  `item["Caption"] = "Renamed"`) and the mapping environment as `ctx` (`ctx.regex`, `ctx.template`, `ctx.favourite`).
  Scripts are compiled when the configuration loads, so syntax errors report the mapping id and rule name instead of
  failing mid-refresh. Existing mapping files are unchanged and keep running as `dsl`. The embedded runtime lives in a
  new workspace crate, `tuliprox-scripting`, so later features (filters, renames, messaging) can reuse it. Rhai's
  module system is compiled out, so `import` is rejected when the configuration loads and a script cannot load other
  files from disk. The documentation's Rhai examples are executed by the test suite. See
  [Rhai scripts](docs/src/configuration/mapping-dsl.md#23-rhai-scripts-type-rhai).

- **External log shipping via syslog and NDJSON (`log.syslog`).** Application log records can now be streamed
  asynchronously over UDP to an external collector (such as Vector, rsyslog, Logstash, or Fluent Bit) without
  blocking media processing. Supports RFC 5424, RFC 3164, and NDJSON wire formats, an optional independent remote
  log level, bounded memory queues with drop-on-full semantics, and live configuration reloads without restart.
  Configurable via `config.yml` or the Web UI under Config → Log. See
  [Logging](docs/src/configuration/config.md#3-logging-log). Measured cost of the log call on the reference
  machine (release, `syslog_hot_path_cost`): 437 ns/record with no sink and 837 ns/record with the sink enabled,
  i.e. roughly 400 ns per shipped record, dominated by the datagram formatting and the queue hand-off.

- **New mapper built-in functions: `title_case`, `slug`, `normalize_spaces`, `coalesce`, and `deunicode`.** Five new
  helper functions for playlist transformations in the mapper DSL:
  - `title_case`: Capitalizes the first character of every word and lowercases the rest: `@Title = title_case(@Title)`
    turns `us: tnt hd` into `Us: Tnt Hd`. Only whitespace separates words, so `spider-man` becomes `Spider-man`. An
    optional array keeps listed acronyms in capitals: `title_case("us: tnt hd", ["TNT", "HD"])` becomes
    `Us: TNT HD`. The existing `capitalize` still touches only the first character of the whole string.
  - `slug`: Converts text into a lowercase, ASCII-transliterated slug with `-` separators (`slug("US: HBO Max HD!")`
    becomes `us-hbo-max-hd`).
  - `normalize_spaces`: Collapses multiple consecutive whitespace characters into a single space and trims outer
    edges (`normalize_spaces("  US |  ESPN   HD  ")` becomes `US | ESPN HD`).
  - `coalesce`: Returns the first non-empty, non-blank value across arguments (`@Logo = coalesce(@Logo, @Logo_Small, "default.png")`).
    Arguments are evaluated left to right and evaluation stops at the first usable value.
  - `deunicode`: Transliterates Unicode characters to their closest ASCII representation (`deunicode("Univisión: Café y Noticias")`
    becomes `Univision: Cafe y Noticias`).

- **Configurable credential generation for new users.** The username, password and token pre-filled when creating
  an API user in the Web UI can now be tuned via `credential_generation` in `api-proxy.yml`: length (1-64), allowed
  `chars` with ranges, `exclude`, or ordered `segments` (for example 3 letters followed by 3 digits). Defaults match the
  previous behavior (6 characters). Only ASCII letters, digits and `! . _ ~ -` are accepted. Editable in the Web UI
  under Config → Api.

- **`playback_provider` input option.** Binds a global `provider` profile to an input whose `url` and alias URLs are
  plain `http(s)://` URLs. Mappings that rewrite channel URLs to `provider://<name>/...` now resolve on such inputs
  instead of failing with `Provider config for '<name>' not found in input` (HTTP 503), so CDN URL failover works for
  independent playlists. Available in the input editor of the Web UI.

- **Shared HLS origin transfer telemetry.** New optional `reverse_proxy.hls_origin_telemetry` block (off by default)
  measures the existing origin fetches for segments, maps, keys and manifests: time to headers, first byte and body
  completion, bytes, status, outcome and failure phase, with queue wait separated from network time. Aggregates keep
  availability and transfer quality apart and report sample coverage and freshness. Transfer-quality values stay `null`
  when unmeasured or stale; availability values such as `success_ratio` are not nulled by freshness, so check
  `availability.last_sample_age_ms`.
  The bounded recorder counts dropped events, adds no provider requests and exports no credentials or origin URLs.
  Configurable in the Web UI under Config → Reverse Proxy. Read it at `GET /api/v1/hls/origin-telemetry` or via the
  MCP tool `get_hls_origin_telemetry`. See
  [Shared HLS Origin Telemetry](docs/src/operator/hls-origin-telemetry.md).

- **Plex, Emby and Jellyfin libraries become separate categories.** Every imported media server library is now its
  own playlist group named after the library (for example `Movies 1`, `Movies 2`), so it shows up as a separate
  category in Xtream, M3U and every other output instead of one `Media Server Movies` / `Media Server Series` group.
  Libraries sharing a name on one input are merged into one group. Mappings, filters and `sort` rules that matched
  the old `Media Server Movies` / `Media Server Series` group names must use the library names instead.

- **Logs is a standalone Web UI view.** The live log console moved out of the Stats view into its own sidebar entry
  (Dashboard, Stats, Streams, Logs) for both the expanded sidebar and the collapsed/mobile icon bar. It fills the full
  page height, shrinks down to a minimum height and then scrolls. It requires the same `system:read` permission as
  Stats, can be selected as `web_ui.landing_page: logs`, and only streams logs while the view is open. The Stream
  History entry now uses the `Clock` icon.

- **MCP server for AI assistants.** A new `mcp:` block in `config.yml` mounts a Model Context Protocol endpoint
  (`POST {web_ui_path}/mcp`, Streamable HTTP with plain JSON responses) that lets MCP clients such as Claude Desktop,
  Cursor or ChatGPT inspect Tuliprox through tools (status, active streams, effective config, playlist update status,
  stream history, QoS snapshots, event stats, public IP). It is off by default (`mcp.enabled: false`) and read-only by
  default (`mcp.read_only: true`); with `read_only: false` the `update_playlists` and `update_geoip` tools become
  available. Tools are thin adapters over the existing `/api/v1` routes, so the caller's Web UI token and RBAC
  permissions decide what is allowed: a missing or expired token is a real HTTP `401`, a missing permission surfaces as
  an `isError` tool result. Without Web UI authentication the server is forced read-only and logs a warning. Browser
  requests are protected against DNS rebinding by an `Origin` check (`mcp.allowed_origins` for reverse proxies that
  rewrite `Host`; entries are validated as `scheme://host[:port]` origins at load time), and tool results are
  truncated at `mcp.max_response_bytes`. The `get_config` tool redacts passwords, secrets, tokens and user names
  before the result leaves the server. Clients that only speak stdio use the built-in bridge
  `tuliprox --mcp-stdio --mcp-url <base-url>`, which logs in with `TULIPROX_MCP_USER` and `TULIPROX_MCP_PASSWORD`. The block can also be edited in the
  Web UI on the new **MCP** config page. See [MCP server](docs/src/operator/mcp.md).
- **MCP tools to read stored playlists and debug EPG.** New read-only tools `list_playlist_sources`,
  `query_playlist_items`, `query_target_epg_channels` and `get_target_epg_channel` (REST: `GET /playlist/sources`,
  `/playlist/items`, `/playlist/epg/channels`, `/playlist/epg/channel`, permission `playlist.read`). A client lists the
  stored records of a target or input per cluster with paging (`offset`, `limit` up to 500), substring search, group
  filter and field projection, and inspects the processed per-target EPG: channels without programmes, expired or
  currently empty channels, EPG ids that no playlist item uses, and playlist items whose EPG id is missing or unmatched
  (`epg_status`). Only stored data is read, provider URLs are never returned, and the tool schemas plus the new
  `initialize` `instructions` tell the client every parameter and field. See
  [MCP server](docs/src/operator/mcp.md).
- **Unreadable stored records are reported by the playlist items endpoint.** `GET /playlist/items` and the MCP tool
  `query_playlist_items` now return `skipped_records` (always present, `0` for a healthy database). When stored records
  could not be decoded they are missing from the listing and from `total_matched`, and a `note` states that the
  listing is incomplete; before, they were only logged. `GET /playlist/epg/channels` and the MCP tool
  `query_target_epg_channels` return the same kind of hint as `skipped_playlist_records` (always present): when stored
  playlist records could not be read, `referenced_by_playlist` and the `unreferenced` filter may be wrong for channels
  used only by those records, and the `note` says so.
- **Emby and Jellyfin inputs import their libraries.** `type: emby` and `type: jellyfin` inputs now import the selected
  movie and TV libraries like Plex inputs do, and Tuliprox proxies direct playback (with `Range` support) and artwork
  without exposing server URLs or tokens to clients. Credentials are resolved from `media_server.token`, then
  `media_server.api_key`, then a login with the input's `username` and `password`; `media_server.user_id` selects the
  user for non-admin tokens. The login session is reused across refreshes and playback and renewed once when the
  server invalidates it. Jellyfin requests use only the `Authorization: MediaBrowser` header, so imports keep working
  with Jellyfin 12.0, which removes the legacy `X-Emby-Token` and `api_key` authentication. Missing (virtual)
  movies and episodes are not imported; remote or `.strm` sources are imported but not playable. The Update tab
  offers Update and Refresh for these inputs. See [Media server inputs](docs/src/configuration/source.md#27-media-server-inputs-plex-emby-jellyfin).

- **Maintenance mode.** Inputs can be put into maintenance from the new dashboard card or through
  `/api/v1/maintenance` (`*` addresses all inputs). New streams of an input in maintenance get the new
  `maintenance.ts` custom video; playlist and EPG updates keep the last persisted state, and probes, metadata
  resolution, Stalker refreshes and DVR starts do not contact the provider. Running streams and recordings continue.
  The state is stored in `maintenance.json` and survives restarts. New permissions `maintenance.read` and
  `maintenance.write`. See [Maintenance mode](docs/src/rest-api-cookbook.md#maintenance-mode).
- **Optional fast start for shared live HLS.** `reverse_proxy.hls_cache.startup.mode` selects `conservative`
  (default, unchanged behavior), `first_ready` (admits playback after one processed start segment) or `progressive`
  (streams the raw TS start segment while the shared origin fill is still running). Progressive replay memory,
  reader lifetime and deferred repairs are bounded by the new `startup` limits; revision files share the existing
  disk cache limits. Archive, encrypted and fMP4/MAP sessions keep the existing path. The Web UI exposes the mode
  and its limits. See [Optional startup modes](docs/src/configuration/shared-hls-configuration.md#optional-startup-modes).
- **Optimistic fast start for shared live HLS.** `startup.mode: optimistic` works like `progressive`, but publishes
  the first playlist as soon as the head segment has data and its successors were accepted by the origin, instead
  of waiting for data from three segments. Successor fetches start together with the head. Opt-in; the default
  stays `conservative`.

- **Personal Web UI table layouts.** Show or hide optional columns, reorder them with mouse, touch, or keyboard,
  and save layouts per account. Restore defaults, cancel drafts, and resolve conflicting saves without losing edits.
  Settings are stored under `<config_path>/user_settings/`; installations without Web UI authentication share one layout.
  The `/api/v1/me/settings` endpoints expose the caller's preferences with ETag-based updates.
  Accounts CSV layouts are scoped to their header schema. See [Personal table layouts](docs/src/features.md#personal-table-layouts).

- **Target-owned discovery with TMDB Trending.** `target.curation` combines optional Trakt and TMDB sources under one
  `full`/`curated` policy. TMDB supports movie/TV day/week feeds with a unique-reference `limit` (default 100, range
  1..=500) and guarded internal pagination. It uses its own Bearer token, exact same-kind TMDB-ID matching, and optional
  Xtream category projection. Every active selector is required; failed fetches retain finalized target artifacts in both
  modes. M3U/STRM keep normal selected entries, without Xtream aliases.
  Legacy `output[].trakt` remains supported but cannot coexist with the new declaration on one target. Source Editor
  preserves the YAML-owned block and shows ownership hints; the dashboard version card now includes TMDB Credits.

- **Runtime liveness watchdog.** An optional heartbeat/watchdog detects a wedged
  async runtime (process alive, scheduler no longer making progress, logs stop) and logs a diagnostic snapshot with
  runtime metrics and a per-thread `/proc/self/task` inventory. It is opt-in and off by default (`TULIPROX_WATCHDOG=1`
  to observe, `=2` to also restart the process on a confirmed stall), and exposes its state through the `/healthcheck`
  `runtime` object.

- **Trakt curation can now select one target-wide VOD/Series catalog and project Xtream categories independently.**
  `output[].trakt.catalog_selection` accepts `full` (the compatibility default) or `curated`;
  `include_xtream_base_categories` defaults to `true`; and each list/chart has a default-true
  `create_xtream_category`. Existing YAML therefore keeps the full catalog, normal Xtream categories, and current
  category-scoped alias IDs. Selection-only selectors may omit `category_name`, while category-producing selectors
  still require it. The Source Editor exposes the same controls in all supported locales.
  - Curation now evaluates exact surviving target UUIDs after favourites, group merge, and post-merge content
    deduplication. M3U and STRM receive selected normal entries rather than Xtream aliases, while Xtream watch behavior
    continues to observe its category view.
  - Every enabled list/chart is required for a refresh. Partial selector success, missing/invalid credentials, request
    failures, malformed responses, and incomplete pagination now fail that target before IDs, persistence, cache, or
    watch effects instead of publishing a partial/base fallback.
  - A complete empty or no-match result under `catalog_selection: curated` intentionally clears managed VOD/Series
    Xtream, M3U, and STRM state while preserving Live. Ordinary or failed empty refreshes retain previous artifacts.

- **`.env` file support for secrets and environment variables:** Tuliprox now automatically loads environment variables
  from a `.env` file at startup.
  - **Discovery order:** searches `--env-file <PATH>` (or `-e`), `TULIPROX_ENV_FILE`, then `<config_file_dir>/.env`
    (if `-c` was supplied), `<config_path>/.env`, `<home_path>/.env`, and `./.env`.
  - **12-factor compatibility:** variables already present in the host/Docker environment take precedence and are never
    overwritten.
  - **Safe thread model:** `.env` values load once at application startup and require a service or container restart to change.
  - An example configuration template is provided at `config/.env.example`.

- **Target-specific bouquet filters are now managed directly from the Source Editor.** Each target shows its current
  bouquet status below the regular filter settings and opens a full-size editor for selecting Live, VOD, and Series
  groups. Bouquet filters support both whitelist and blacklist mode, are stored by the target's unique name, and take
  effect on the next playlist update. Leaving every cluster unselected means no bouquet restriction; an individual
  cluster may intentionally have no selected groups while another cluster remains configured.

- **Per-cluster update quality guards for Xtream, Stalker, and M3U inputs.** Optional `update_quality` thresholds
  compare Live, VOD, and Series item counts with the last accepted cluster and retain its data when a candidate falls
  outside the configured range. Xtream retains its active cluster database and categories; Stalker retains its active
  manifest entry and generation. M3U evaluates the clusters within one downloaded document and combines accepted
  candidates with retained clusters before persistence. Quality rejections are reported as partial updates, separately
  from technical failures. Omitted thresholds default to `0`, disabling the guard; `100` requires an unchanged item
  count. The Source Editor exposes these settings through the shared range-slider component.

- **Input-focused playlist updates in the Web UI.** The Update tab now provides compact input cards with consistent
  status badges, last-update times, and selection of affected targets by stable ID. Available actions follow each
  input's capabilities: Xtream, Stalker, and M3U offer Update, Refresh, and Force Update; Plex offers Update and Refresh;
  Library offers Rescan. Update may reuse a valid cache, Refresh bypasses cache reads while enforcing quality, and
  Force Update bypasses both for the selected input without changing saved configuration. Selected targets rebuild
  with all their required inputs; the bulk action remains separate. Existing target-name API requests remain supported.

- **Collapsible pipeline transparency instead of a permanent update log.** Update Details separates input/cluster
  outcomes from target processing and output status. It shows available quality thresholds and evaluations, actual
  cache/provider origin, effective update mode, and correlated run details. Target summaries use the configured
  processing order and label Filter/Rename/Mapping counts as configured rules, not runtime hits. Technical failures,
  quality rejections, and unavailable facts remain distinct. A running target rebuild keeps its run's status and
  details until completion, even when a follow-up update has already been queued.

- **Reload-safe input and cluster status.** Completed input results and one latest snapshot per cluster use the
  existing `status.json`, without a separate history or browser persistence. Available snapshots retain the run's
  policy, actual data source, historical quality-guard threshold, quality evaluation, active count, and technical
  outcome. Current correlated runs take priority over persisted snapshots; older status files remain readable and
  missing facts stay unknown. Browser reloads can also restore in-progress state from the running server without
  persisting queued or updating states as completed results.

- **Library rescans rebuild selected targets and expose catalog and scan facts separately.** Rescan completes the
  filesystem scan before rebuilding targets; scan errors prevent the rebuild. A complete, error-free empty scan is
  authoritative, including deletion of the last item, while other required inputs remain available to the target's
  configured filters. Library details show Movies, Series, Episodes, and Total items from the stored catalog; Episodes
  counts stored episode records while Total items remains the movie/series-entry count. Last rescan shows the actual
  scanned-file, media-group, added, updated, removed, and error counts for the correlated run, including reported scan
  failures. Catalog counts survive reloads; unavailable rescan metrics remain unknown rather than being inferred from
  the catalog. Library cards no longer present their catalog as a generic provider/cache acquisition.

- **Target filters can run during processing or immediately before persistence.** The existing scalar `filter` syntax
  remains the `processing` stage. The staged map accepts optional `processing` and `persist` filters; `persist` sees
  the fully finalized state after EPG processing, mappings, merge, deduplication, sorting, numbering, and counters.
  Omitting `processing` no longer requires a match-all filter, and targets may omit `filter` entirely. Presence checks
  use `IS EMPTY` / `IS NOT EMPTY`; `= EMPTY` / `!= EMPTY` remain accepted as compact aliases.

- **Targets can clear invalid EPG IDs without removing playlist entries.** Setting
  `options.clear_invalid_epg_ids: true` clears IDs that do not resolve to processed EPG data, including IDs changed by
  mappings. Without the option, unmatched IDs are preserved. The old `required_epg` name remains a read-only alias.

- **Ten events for the failures that used to be silent**: the registry described states nothing emitted, and several
  subsystems reported their start and their success but never their own failure. The taxonomy is now 42 events (up
  from 32) and gains two domains, `scheduled_task.*` and `notification.*`.
  - **`system.started` / `system.shutdown`** had been registered — and documented — since the registry was written,
    with nothing in the tree emitting either, so an operator who subscribed got silence. One payload carries both
    kinds, so a subscriber can ask for restarts alone: the running version and the bound address on start, the signal
    name on stop. Placement is the whole design: the start event is published *after* the notification bridge
    subscribes, because anything published before it reaches nobody, and the stop event *before* the service tokens are
    cancelled, because that stops the outbox that would carry it. Neither reaches the WebSocket — there is no panel
    that renders them, and the Web UI has necessarily disconnected by the time the second one fires.
  - **`provider.fetch.failed`** reports what kind of fetch failure it was. `ProviderErrorKind` already classified every
    provider failure across all three families and already exposed `is_retryable()` and `needs_operator()` — the two
    questions an operator actually asks — and nothing consumed either, so every fetch failure was counted, logged and
    treated identically. The event carries the classification, the worst error's text, how many there were, and whether
    any of the playlist came through anyway. Severity follows the classification rather than the registry: a `Config`
    failure will not fix itself and is an error, everything else may and is a warning. Input name and error text go
    through `sanitize_sensitive_info`, since both can carry a provider URL with credentials in it.
  - **`provider.pool.exhausted` and `provider.priority.fallback`** — two moments the lineup manager knew about and told
    nobody. `ActiveProvider` reported that connection counts moved; nothing reported that a stream was *refused*
    because every provider behind the input was full. The per-provider current/max-plus-expiry snapshot that
    `log_exhausted_pool_snapshot` built and then discarded unless debug logging happened to be on is now built
    unconditionally on that (already slow) path, and the debug line and the event render from the same structured data.
    Priority fallback — `acquire` walking priority groups high to low and silently falling through when the preferred
    ones are at capacity — is reported on transition rather than per allocation, because the fall-through happens on
    every request while the primary is full and one event per stream start would bury the thing worth hearing; a move
    back towards group zero is a recovery and says so. Input and provider names are sanitized.
  - **`user.connection.denied`**: `ActiveUser` reports connects and disconnects, and a refusal is neither, so the one
    outcome a user actually complains about was the one nothing published — the admission ladder modelled it fully and
    handed it to the caller and nobody else. It carries the user, the address the request was attributed to, and the
    limit that was reached, and it takes `UserRead` rather than the system-wide read: "who was turned away" is the same
    question as "who signed in". Only the strategy path emits; an explicit `Terminate` also resolves to exhausted, but
    that is a requested teardown, not a denial.
  - **`playlist.watch.disabled` / `playlist.watch.unmatched`**: `watch` had one event for everything it knows and three
    ways to stop working without saying so — every pattern failing to compile, which disabled the feature on a typo
    behind a single `warn!`; the target carrying the reserved default name; and a watch state file that could not be
    read or written, which either re-baselined the group (losing the change it should have reported) or dropped it
    entirely. All three now report the reason and, where there is one, the underlying error. The first needed the config
    layer to stop discarding the distinction: an empty `Some` is now load-bearing and means "configured and unusable",
    which is not the same as "not configured". `playlist.watch.unmatched` covers the fourth silence — a pattern matching
    no group looks exactly like a group that has not changed, so a typo in `watch` was invisible.
  - **Watch group contexts**: a `watch` entry can be a map with `pattern` and `on` (`channels`, `group_added`,
    `group_removed`), so groups appearing in or vanishing from a target are reported, filtered per entry. Plain string
    entries keep watching channels only. The target's group titles are diffed against a persisted index
    (`<target>.groups.bin`) that always holds every group, so editing a pattern never reads as a change; first sight
    writes the baseline silently. Group changes arrive in `playlist.watch.changed`; the short-lived
    `playlist.groups.changed` event is gone and its name is accepted as an alias.
  - **`metadata.update.failed` for an input whose tasks burn through their retries**: the completion event only fires
    when a cycle drains *with changes*, and an exhausted task only reached a `debug!`, so an input whose resolves fail
    every time emitted a start and then nothing for as long as it stayed broken — on the bus, indistinguishable from one
    still working through a long queue. The worker now counts the tasks that exhaust their retries during a cycle and
    reports the input, the count, whether anything resolved anyway, and the last error. Reported alongside the
    completion rather than instead of it: a cycle can both produce changes and exhaust tasks, and the completion is what
    triggers the downstream playlist update. Per cycle rather than per task, since a provider that has stopped answering
    fails every item behind it.
  - **`scheduled_task.failed`**: the playlist update and the library scan report their own outcomes, but the GeoIP
    refresh had no terminal event of its own — it logged one line and moved on — so an operator running on a stale
    database never found out. It carries the task type and the cron expression that triggered it. The task is typed as
    `ScheduleTaskType` rather than a free string, so a task added to that enum cannot be reported under a name nothing
    recognises. A disabled GeoIP update stays silent: the task ran and correctly found nothing to do, which is not a
    failure.
  - **`notification.dead_lettered`** was registered and documented; the outbox detected the condition, bumped
    `health().dead_lettered` and logged to `notification::audit`, and nothing subscribing to the bus could learn that a
    notification had been permanently lost. It is now emitted at the point the outbox gives up, carrying the event id,
    the attempt count, the channels that never accepted it, and when it was first enqueued. It is deliberately *not*
    notifiable and deliberately absent from `NOTIFIABLE_KINDS`, so the bridge is not even woken for it: this event
    exists because delivery failed, and enqueueing a notice about it into the same outbox against the same channels that
    just failed is the loop its registry entry warns about. Operators still get the audit line and the counter, and
    plugins see it on the bus. Emitted at the attempts-exhausted site only — a notification every channel rejects as
    permanent is also dropped, but that path cannot yet be told apart from a clean delivery.
  - **`library.scan.failed`** — see Breaking Changes. `EventKind` gains it alongside the progress kind rather than
    reusing it: progress is high-frequency and a scan failure is not, so a subscriber that only wants failures should
    not have to take the tick firehose to get them.

- **Open-world notification system**: adding a notification channel or a notification event is no longer a change
  across ten sites in three crates.
  - **Events are ids, not an enum.** An event is a dotted `domain.event` string with a registered severity and
    description. 42 events are registered today, spanning `system.*`, `playlist.*`, `recording.*`, `provider.*`,
    `config.*`, `library.*`, `metadata.*`, `user.*`, `auth.*`, `stream.*`, `scheduled_task.*` and `notification.*`. The
    Web UI event picker is driven by the registry, so an event added in the backend appears in the UI without a
    frontend change, and template discovery
    iterates the registry instead of a hardcoded eight-variant list that silently made new kinds undiscoverable.
  - **Four new channels**: `ntfy` (self-hosted push, no account or bot token), `gotify`, `slack` (real Block Kit
    header/section/context blocks rather than a re-used Discord embed), and `command`, which runs a local program with
    the event JSON on stdin. The command channel executes the binary directly rather than through a shell, so there are
    no quoting rules and no shell-injection surface from event content; a missing binary is a permanent failure, while a
    non-zero exit or timeout is retried.
  - **Webhook HMAC signing**: the REST channel takes an optional `signing_secret` and sends an HMAC-SHA256 of
    `{timestamp}.{body}` as `X-Tuliprox-Signature`. The timestamp is inside the signed payload, so a captured request
    cannot be replayed with a fresh header. Verified against the RFC 4231 test vector.
  - **Per-channel routing**: each channel accepts an optional `routing` block (`notify_on`, `min_severity`,
    `quiet_hours`, `max_per_hour`, `dedup_window_secs`), so "critical to Pushover, everything to Discord" is now
    expressible. An absent block inherits the global subscription, so existing configs are unaffected. Quiet hours
    **defer** rather than drop — an overnight outage nobody hears about afterwards is worse than one that arrives late —
    and the hourly ceiling emits one "further notifications suppressed" line when it trips so the silence is
    distinguishable from a dead notifier.
  - **Durable delivery for every notification.** The outbox moved out of the recording supervisor, is no longer gated on
    the recording config, and starts unconditionally once the listener is bound. Playlist stats, watch changes, disk
    alerts and provider warnings previously fanned out and discarded every outcome, so a transient `502` lost them
    permanently. Entries key pending channels by stable string id, so an outbox written by a build that knows a newer
    channel no longer fails to deserialize and take every pending notification down with it. Entries left in
    `recording_notification_outbox.json` are adopted into `notification_outbox.json` exactly once.
  - **Failures are classified.** `408`/`429`/`5xx` are transient; other `4xx` are permanent and dead-letter immediately
    instead of burning every attempt on a request that will fail identically forever. A provider's `Retry-After` — both
    legal header forms, with a past HTTP-date clamped to "retry now" — wins over our own backoff rather than retrying
    straight back into the rate limit.
  - **Every event renders on every channel.** One notification envelope carries id, severity, timestamp, instance, dedup
    key, title, body and the typed payload, with `title` and `body` always populated. Pushover gains template support,
    sends `title` separately and maps severity onto its own priority scale — it previously pushed raw `serde_json` dumps
    of watch changes and playlist stats to phones. Every channel's severity maps onto the target's own priority scale
    rather than being dropped.
  - **A test endpoint**: `POST /api/v1/config/messaging/test` renders and optionally sends a chosen event to a chosen
    channel and returns the per-channel outcome *and* the exact rendered body. `preview: true` renders without sending,
    so a template can be iterated without spamming a channel. It deliberately bypasses `notify_on` and the suppression
    window — the operator asked for this one explicitly.
  - **Typed provider account events**: `provider.account.status_changed`, `.expiring` and `.expired` replace account
    status and expiry warnings that previously landed in the generic info/error buckets, so subscribing to "my account
    is about to expire" no longer means also receiving every processing error. All three carry a dedup key, since they
    are re-evaluated on every playlist refresh.
  - Section 5 of the operator documentation is rewritten for this model: the glob grammar, a table of all registered
    events with their default severities (checked against the registry by a test in both directions), per-channel
    routing, delivery semantics, the new channels, and the uniform `event.*` template context alongside every legacy
    key. The table sits between generated-block markers and is checked against the registry by a test in both
    directions, so a registered event missing from the table — or a table row for an event that no longer exists — is a
    test failure rather than stale documentation.

- **Event bus as the single event backbone**: the WebSocket bus and the notification layer used to be two disconnected
  worlds with their own emitters. They are now one taxonomy that plugins, notifications and the Web UI all read.
  - The notification pipeline subscribes to the bus, so every bus event — playlist updates, config changes, library
    scans, user connections, metadata updates, recording changes — can be notified on, and every future event comes
    along with it. Everything defaults to unsubscribed, so an upgrade does not start messaging anyone until `notify_on`
    asks for it. High-frequency variants (progress ticks, download deltas, periodic system info) are deliberately not
    notifiable; their terminal counterparts are what get through.
  - Nine notification-only lifecycle events moved onto the bus (disk alerts, config reload failures, playlist watch
    changes, the three recording lifecycle events, and the three provider account events), so they now reach plugins and
    subscribers rather than only operators on mail.
  - **New events**: `user.created` / `.updated` / `.deleted` for API-proxy user CRUD, `stream.probe.failed` for ffprobe
    failures, `config.reload_failed`, and the auth audit events below. User events carry username, target and state —
    never the password or token; probe failures carry a sanitized URL and are deduplicated per input, so a provider
    outage notifies once instead of once per channel behind it.
  - **`GET /api/v1/events/stats`** (behind `system.read`, like `/status`) reports the bus counters — emissions per kind,
    emissions with no subscriber, and the size of every gap a lagging subscriber was told about — plus a 256-entry ring
    of recent events with their kind, uptime and outcome, including the ones that were coalesced. "Why did my
    notification not fire?" was otherwise unanswerable without a debug build.
  - **State snapshots on connect**: events that describe current state rather than an occurrence (the system-info and
    downloads samples) are retained, so a Web UI session that connects between samples gets them immediately instead of
    showing empty panels for up to three seconds. Occurrences are never replayed.
  - **Graceful shutdown**: the stream-meter registry is flushed at shutdown, so a stream still running when the server
    stops no longer loses its last window's transferred bytes.
  - **Plugin subscription seam**: a plugin manifest's `events.*` list resolves to a subscription mask, with unknown names
    reported rather than silently narrowing what the plugin asked for, and every event defines its own JSON payload.

- **Authentication hardening**: sign-in throttling, token revocation, and an audit trail.
  - **Login throttling**: `/auth/token` used to verify an argon2 hash, answer `401` and forget, so a password list could
    be worked against it as fast as the hash function allows. Failures are now counted on two dimensions — client
    address, which stops one host grinding a list, and username, which stops a distributed attack converging on one
    account. Three free attempts, then 2s doubling to a 15-minute ceiling, answered as `429` with `Retry-After`. The
    check runs *before* the argon2 verify, and a correct password clears the block immediately. Usernames are
    canonicalised the way the rest of the auth path compares them, so `Alice` and `alice` share one budget.
  - **Token revocation**: the tokens this server mints are stateless JWTs, so a leaked one previously stayed valid until
    it expired — there was no way to end a session or respond to a compromise short of rotating the signing secret,
    which kills every session at once. `POST /auth/revoke/{username}` ends one principal's sessions across both identity
    namespaces and `POST /auth/revoke` ends everyone's; both require `UserWrite`. Revocation is a per-subject watermark
    ("everything issued at or before this instant is dead") rather than a deny-list, so it is bounded in size and can
    express "sign out everywhere" and "revoke everything issued before the breach". It is persisted — a revocation that
    stopped applying at the next restart would be a security control in name only — and a revocation file that will not
    parse is a startup error rather than an empty store. The refresh endpoint checks revocation too.
  - **Auth audit events**: sign-ins, rejected sign-ins, throttled sign-ins and permission denials reach the bus as
    `auth.sign_in.succeeded` / `.failed` / `.throttled` and `auth.permission.denied` — previously they went to a log line
    and nowhere else, so the events that matter most for spotting an intrusion were the ones nothing could subscribe to.
    Each is a separate event id, so a subscriber can ask for the failures without being woken by every successful
    sign-in. The record holds a username, an address and an outcome; the password and the token are not in the type at
    all rather than being redacted at each render site, because these records reach Telegram, webhooks and shell
    commands. Notifications dedupe per principal, address and outcome, so a password-guessing run is one piece of news
    rather than one per attempt. They require `UserRead`, not `SystemRead`, and are not pushed to the Web UI socket.

- **Providers remember what they already told us**: Stalker capability knowledge — whether a portal implements
  `get_all_channels`, which handshake recipe worked, which of several endpoint candidates answered — was discovered and
  then thrown away, so every refresh re-probed endpoints already known to `404` and replayed a chain whose answer was
  known. Replaying a full handshake chain against a portal with stale credentials looks, from the provider's side, a lot
  like credential stuffing. The snapshot is a hint rather than a contract: every claim carries the instant it was
  observed and expires after a day, a remembered endpoint is moved to the front of the candidate list rather than
  replacing it, and a clock that has run backwards leaves the snapshot alone. A JSON-file store (one file per input,
  written through the workspace atomic-write helper, ignoring a corrupt file rather than failing) is included for
  persisting it across restarts; the composition root does not load or write it yet, so today the memory lasts for the
  life of a client.

- **Streaming provider catalogs**: `get_live_streams` and friends buffered an entire provider catalog into memory before
  the caller saw a single row. They now have a streaming variant that hands over batches as they arrive, matching the
  shape the bulk-EPG path already had. The trade is made explicit rather than hidden: the accumulating sink can still
  restart pagination on the next endpoint candidate after a mid-catalog failure (which is why a truncated catalog is
  never returned as success), while the streaming sink reports that it can no longer restart once a page has been
  released, and an error there means the delivered batches are an incomplete prefix.

- **DVR Feature**: a full digital video recorder built around a queue-mutation boundary with a typed `QueueMutationError`,
  atomic edit/quota rollback, O(1) edit writes via a remembered `RecordingLocation`, server-side conflict preview
  (`POST /api/v1/recording/conflicts/preview`), and a `ConflictSeverity` of `NoKnownConflict` / `PossibleCapacityWait` /
  `LikelyMissedWindow`. Three background supervisors start once the HTTP listener is bound, honour the `downloads`
  cancellation token, and re-read their config each tick so a reload applies without a restart:
  - **Startup reconciliation** finishes or undoes deletions interrupted by a crash (tasks whose
    `recording.deleting_previous_state` was set), and repairs queue/rule-store drift.
  - **Retention** performs the age, count, and disk-watermark sweeps described in the operator guide
    (`tuliprox/docs/src/operator/dvr.md`).
  - **Notification outbox** delivers lifecycle notifications durably, retrying **per channel** with capped exponential
    backoff and dead-lettering after `max_attempts`. A notification that reached Telegram but not Discord is retried
    only against Discord, so retries stay compatible with the at-most-once contract.
  - `GET /api/v1/recording/health` (administrator only) reports each supervisor's last-tick timestamp, the outbox
    depth, and the dead-letter count.

  Two WebSocket notifications carry the recording subsystem: `RecordingChanged` (any queue mutation) and
  `RecordingRulesChanged` (rule-store mutation). The cancel-recording-task endpoint emits both because cancelling
  future rule recordings mutates the queue as well as the rule store.

  Authorization is gated by `Claims::is_system_principal`, which now requires both `username == "recording-supervisor"`
  *and* `subject_id.is_builtin_admin()` so a web user registered with the sentinel name cannot forge the system bypass;
  the supervisor is the only path that mints both.

  Media opens for catalog, range, full-body, thumbnail and subtitle flows go through `no_follow_path_in_root`, which
  walks every component from `recording_root` to the leaf with `symlink_metadata`. A symlink at any intermediate path
  such as `<root>/users/alice` is rejected before `File::open` follows it, closing the `<recording_root>/users/alice -> /etc`
  containment bypass.

  `bin/dvr_doctor.sh` exposes supervisor health, the effective recording config block, the quota ledger and on-disk
  state as one read-only dump suitable for a support ticket.

- **Automatic Xtream Account Expiration Refresh**:
  - Server mode now refreshes missing or soon-expiring Xtream `exp_date` values directly through each account's
    `player_api.php` credentials, independently of playlist updates and reseller Panel API provisioning.
  - Per-account daily checks, five-minute panel-wide spacing across aliases, and a six-hour panel cooldown after
    transport, HTTP 403/429, or server failures reduce the risk of provider bans.
  - Updates are persisted in 15-minute batches to source YAML and Xtream alias CSV files, with timestamped backups,
    atomic writes, durable throttle state, and a single in-memory config refresh per batch.
  - Accounts reported as expired are persisted and disabled immediately; Tuliprox does not re-enable them
    automatically.

- **QoS snapshot compaction**: `qos_aggregation.compaction_interval_secs` now periodically rebuilds
  `qos_snapshot.db` to reclaim storage from expired snapshots. It defaults to daily; set it to `0` to disable
  automatic compaction without changing QoS summary windows.

- **STRM metadata naming option**: STRM outputs now accept `use_metadata: true` to prefer media metadata names for
  generated folders and filenames. The default remains the target's processed title, so title rename and mapping rules
  apply to STRM paths without additional configuration.

- **Mapping block `stage` (`processing` / `after_epg`)**:
  - Each `mapping.yml` block now accepts an optional `stage`. The default `processing` keeps the block at the
    target's `M` slot; `after_epg` runs once EPG channel IDs and logos are enriched so mappers can react to
    them. Counters still run after the final merge and sort. The shared `MappingStage` enum rejects unknown
    values, and the directory merge fails configuration loading when one mapping id uses conflicting stages.
  - Mapping-directory merges now preserve declaration order and the first block's `match_as_ascii` value.

- **Mapper Read-Only Metadata Fields**:
  - Mapper scripts can read `@Input` and `@Type` directly and use them as regex sources or map keys.
  - Assignments to these immutable fields are rejected while all existing read-write fields remain assignable.

- **Dependency-aware parallel playlist updates**:
  - `process_parallel: true` now downloads independent inputs concurrently and starts each source's targets as soon as
    its required inputs are ready.
  - Added optional non-zero `inputs[].sequential_group` IDs to serialize complete refreshes that share provider
    credentials or another upstream ban constraint.
  - Target preparation remains configuration-ordered, while final persistence overlaps only for disjoint normalized
    storage, M3U, and STRM paths.
  - Stalker Live/VOD/Series/EPG selections publish atomically and resume a durable completion checkpoint after a crash.
  - Playlist update progress messages identify the affected input.

- **New Stalker Portal Integration**:
  - Added first-class Stalker input support to Tuliprox.
  - Added Stalker catalog preview support in the protected Web UI playlist endpoints.
  - Added Stalker playback URL materialization with runtime `create_link` refresh for stale or expired temp links.
  - Added typed handling for portal-internal auth/session body codes such as `44` and `440..449` so Stalker playback refresh can react to them.
  - Added Stalker bulk-EPG ingestion with streaming parse and batched persistence to avoid buffering the full payload in memory first.
  - Added explicit unresolved-item semantics for Stalker playlist entries: Tuliprox keeps Stalker playback metadata without
    exposing raw portal `cmd` values as playlist URLs.
  - Added follow-up hardening for Stalker temp-link playback modes, runtime stale-URL invalidation, endpoint-preference ordering,
    and soft session-TTL refresh behavior.
  - Added explicit Stalker transport-policy handling: Tuliprox only proxies `http`/`https` playback URLs and rejects unsupported `rtmp`/`rtsp`
    commands up front.
  - Added the remaining Stalker config fields to the Web UI, including device identity overrides and per-action response-size caps.
  - The remaining open edge case is portal-specific header/cookie forwarding for temp-link media requests; fresh temp-link resolution
    itself is already implemented.

- **Shared HLS stale-origin recovery and finite terminal tails**:
  - Detects reachable-but-stale HTTP `200` origins from host/epoch-local progress evidence and retains the complete
    configured acceptance burst, including all derived `beast` lanes and slots.
  - Uses lease-specific READY reserve, measured playback position, recovery ETA, and transition margin for admission,
    recovery, and cutover; publication lateness and request counters no longer terminalize playback.
  - Validates critical MPEG-TS handoffs with bounded read-only `mpeg2ts-reader` inspection without modifying origin,
    candidate, or cached media.
  - Prepares twelve finite terminal TS blocks ahead of cutover with target-duration timestamp stride and measured asset
    duration, then serves compatible warm terminal manifests as HTTP `200` with discontinuity, optional key reset, and
    `#EXT-X-ENDLIST` on lease- and generation-bound routes.
  - Adds bounded autonomous terminal-commit retries, sticky terminal leases, GC protection for referenced live tails,
    and operational alert/rollout guidance for probe, bundle, recovery-deadline, and commit-retry failures.

- **ICS Calendar EPG Sources**: Import iCalendar (`.ics`) events as XMLTV EPG data with M3U and Xtream channel
  assignment, Smart Match support, configurable four-hour dummy gap filling, bounded atomic cache downloads, and
  aggregated warnings for recurring events that are detected but not expanded yet.

- **Extended EPG Programme Metadata**:
  - XMLTV imports now preserve all programme `<category>` elements, including optional `lang` attributes, as well as
    the presence of `<live/>` and `<new/>` tags.
  - The metadata is retained while merging EPG sources, persisted for M3U and Xtream targets, and included in served
    XMLTV output and Web UI EPG previews.
  - ICS `CATEGORIES` properties are converted into individual XMLTV categories, including repeated properties and
    escaped commas; ICS events do not infer `live` or `new` without an unambiguous source value.
  - Existing persisted EPG data remains readable and defaults the new metadata to empty categories and unset flags.

- **Trakt Charts**: Xtream Trakt integration can now build virtual categories from public Trakt charts via `trakt.charts[]`.
  - MVP supports `movies/shows` with `trending` and `popular`.
  - User-owned Trakt lists remain configured separately under `trakt.lists[]`.

- **Update Log In Playlist Update View**:
  - The Playlists → Update view now shows a terminal-style log that accumulates `PlaylistUpdateProgress` and
    `LibraryScanProgress` events in real time, prefixed with `[playlist]` / `[library]` and a local `HH:MM:SS`
    timestamp, with auto-scroll to the latest line and a FIFO cap of 500 entries.
  - The log is cleared synchronously when the user clicks either the playlist Update or the library Update button,
    so each run starts with a fresh view.
  - Styled to match the dark monospace look of a console (uses existing theme CSS variables for background, border,
    and text color) and honors the same touch / overflow behavior as the rest of the view.

- **Session Expiry Handling**:
  - The Web UI now schedules a client-side logout when the JWT expires, showing a notification and returning the
    user to the login screen instead of silently failing with 401 errors.

- **Guided Empty States**:
  - Empty lists now show a short hint explaining what to do next instead of just "No content",
    applied to HDHomeRun devices, schedules, the API proxy server list, the playlist explorer, and the EPG viewer.

- **Status Health Banner**:
  - A single green/amber/red health indicator in the header aggregates the realtime connection, backend status,
    and provider connection capacity, with a hover breakdown and click-through to the Stats view.
  - The banner now switches to amber ("degraded") only when **every** input group is exhausted. A busy provider
    with available fallback capacity (another enabled alias or input in the same group) stays green, matching
    the `/ready` endpoint. The per-provider 80% warning threshold still colors the individual provider rows in
    the hover breakdown.

- **Readiness Probe Endpoint (`/ready`)**:
  - New `GET /ready` endpoint for load balancers and container orchestration: answers `200`
    (`{"status":"ready"}`) while at least one input group has spare connection capacity, and `503`
    (`{"status":"exhausted"}`) once every input group is fully used. Before provider connections are
    registered it answers `503` (`{"status":"initializing"}`).
  - Capacity is evaluated per input group: an input and its enabled aliases form one group, so a saturated
    primary account still counts as ready while any of its aliases (or any other group) has a free slot.
    Disabled inputs and aliases contribute no capacity.
  - The container-template `docker-compose.yml` documents the probe split: Docker keeps the liveness check via
    `/healthcheck` (restarts on crash, not on transient capacity exhaustion), while orchestrators (k8s, swarm)
    should point their readiness probe at `/ready`. `/api/v1/status` remains the detailed status payload.

- **Live Metric Sparklines**:
  - The Stats cards now show interactive time-series sparklines for CPU, memory, network throughput, active users,
    and active user connections, keeping a rolling history so trends are visible at a glance.
  - Hovering shows a cursor and tooltip with the value at that point
  - System metrics are now sampled every 2 seconds (down from 5) for more responsive charts.

- **Bookmarkable Views (Deep Linking)**:
  - The active view is now reflected in the URL hash (e.g. `#stats`, `#source_editor`), so views can be bookmarked, shared,  
    and navigated directly via URL.
  - Browser back/forward navigation and manual hash edits now switch the active view accordingly.

- **Dev Container Support**:
  - Added a `.devcontainer` setup so the project can be developed in a reproducible container (locally, on a remote
    Docker host, or in Codespaces). It pins Rust 1.89.0, adds the WASM and musl targets, and installs `trunk`,
    `wasm-bindgen`, `cross`, `cargo-edit`, `mdbook`, and `markdownlint-cli2`, forwarding the backend (8901) and
    frontend dev-server (9899) ports.

- **UI Micro-Interactions**:
  - Cards now gently lift with a soft shadow on hover, buttons give a subtle press/ripple feedback when clicked,
    and collapse/accordion chevrons smoothly rotate between open and closed states. All effects honor
    `prefers-reduced-motion: reduce`.

- **Animated Theme Transitions**:
  - Switching themes now cross-dissolves colors, backgrounds, borders, and shadows instead of snapping instantly.
    The transition is applied only during the switch (never during normal hover/interaction) and is fully disabled
    for users who set `prefers-reduced-motion: reduce`.

- **Resilient Sidebar Initialization**:
  - The sidebar no longer panics if the global `window` object is unavailable; resize handling and responsive
    collapse now degrade gracefully instead of crashing the app.

- **Improved Screen-Reader Support**:
  - Toast notifications are now announced by screen readers via an `aria-live` region (errors assertively, others
    politely).
  - The sidebar toggle button exposes its `aria-expanded` state and an accessible label, and the active navigation
    item is marked with `aria-current="page"`.

- **Table Empty-State Message**:
  - Paged/data tables now show a localized "No content" message in their empty state instead of just an icon,
    making it clearer when a query or filter returns no rows. (Table headers already stick to the top while scrolling.)

- **Debounced Filter Editor Input**:
  - Typing in the filter editor no longer re-parses and previews the filter on every keystroke; parsing and change
    notifications are now debounced, keeping the textarea responsive while editing large filters.

- **Persisted UI Preferences**:
  - The sidebar collapsed/expanded state and the stream-history table page size are now remembered across sessions
    (the active theme was already persisted), so the UI restores your last layout on reload.

- **Explicit Button Type On Shared Controls**:
  - The shared `IconButton` and `TextButton` primitives now render with `type="button"`, preventing accidental
    form submission when used inside forms.

- **Disk-Space Alerts**:
  - Added a threshold-based disk-usage monitor (Normal / Warn / Critical) implemented in
    `backend/app/src/api/sys_usage.rs::DiskAlertMonitor`. The background sampler ticks every 2 seconds (fixed,
    not configurable — see `SYSTEM_USAGE_INTERVAL` in that file) and the state machine decides when to emit
    a `DiskAlert` to the existing messaging channels (Telegram, Discord, Pushover, REST).
  - The state machine emits a `DiskAlert` whenever the level is non-Normal **and** (`state_changed` **or**
    `repeat_interval_secs` elapsed since the last notification). Long-running full-disk situations therefore
    re-notify periodically instead of going silent after the initial transition.
  - Configurable thresholds: `messaging.disk_alert.warn_percent` (default `80.0`),
    `messaging.disk_alert.critical_percent` (default `95.0`), and the re-arm interval
    `messaging.disk_alert.repeat_interval_secs` (default `3600`, i.e. 1 hour). The sampling interval is
    **not** configurable.
  - Operators can opt out of disk-alert messages by simply not declaring a `disk_alert` block under
    `messaging`, keeping the feature strictly opt-in and backward compatible.
  - Custom message templates per channel are supported via the standard
    `messaging.<channel>.templates.disk_alert_*` Handlebars hooks (e.g.
    `messaging.telegram.templates.disk_alert_warn`, `messaging.discord.templates.disk_alert_critical`).
    A clear plain-text fallback is used when no template is configured.

- **Shift+Click Range Selection For API-User Playlist Categories**:
  - In the API-user playlist editor, holding `Shift` while clicking a category now selects or deselects the whole
    range between the last anchor and the clicked item.
  - Plain mouse drag without `Shift` still allows normal text selection, while `Shift+drag` no longer shows a brief
    browser text highlight before the range selection is applied.

- **Descriptive Image Alt Text**:
  - Logo images on the login screen and sidebar now use the configured app title for their alt text, and playlist
    channel logos use the channel title, improving screen-reader accessibility.

- **Popup Menu Keyboard Dismissal**:
  - Popup menus now close when pressing `Escape`, in addition to clicking outside, improving keyboard accessibility.

- **Accessible Modal Dialogs**:
  - All dialogs (confirm, content, and custom) now expose `role="dialog"` and `aria-modal`, trap keyboard focus
    within the dialog while open (Tab/Shift+Tab cycle through its controls), close on `Escape` when dismissable,
    and restore focus to the previously focused element when closed. Confirm dialogs also expose their title as an
    accessible label.

- **Recoverable Error Boundary**:
  - Added an `ErrorBoundary` component that wraps each main view (dashboard, stats, streams, downloads, users,
    sources, playlists, EPG, RBAC, config) and the API-user playlist, so a recoverable failure shows a fallback with
    a retry button instead of leaving the section blank — and a failure in one view no longer affects the others.
  - Descendants can report a recoverable error through the boundary's context handle; retrying re-mounts the
    protected subtree so the user can recover without reloading the whole app.

- **Runtime-Discovered UI Languages With RTL Support**:
  - The frontend now reads the available UI languages at runtime from an `assets/i18n/index.json` manifest, so adding a
    language only requires shipping a `<code>.json` locale file and adding an entry to the manifest — no code change.
  - A language picker appears in the toolbar (next to the theme picker) whenever more than one language is available,
    and the chosen language is remembered across sessions.
  - Each language declares its text direction (`ltr`/`rtl`); the document direction is updated accordingly, providing
    baseline support for right-to-left languages such as Arabic.

- **Confirmation For Destructive Download/Recording Actions**:
  - Cancelling a transfer/recording and removing a download entry now prompt a confirmation dialog before proceeding.
  - The confirmation dialog focuses the safe (Cancel) action by default, consistent with other destructive actions
    (delete user, delete target, delete RBAC user/group).

- **Toast Notification UX Upgrade**:
  - Auto-dismiss toasts now show a countdown progress bar that reflects the remaining time before they disappear.
  - Hovering a toast pauses both the dismiss timer and its progress bar, and resumes from where it left off on mouse leave.
  - Error toasts gain a "copy details" action that copies the full message to the clipboard for easier bug reports.
  - The progress bar and entrance animation respect the `prefers-reduced-motion` accessibility setting.

- **M3U Catchup / Archive Preservation And Proxying**:
  - Tuliprox now preserves standard M3U catchup/archive attributes during M3U import and export.
  - Supported preserved attributes include:
    - `catchup`
    - `catchup-days`
    - `catchup-source`
    - `catchup-time`
    - `catchup-correction`
    - `catchup-type`
    - additional unknown `catchup-*` attributes
  - M3U catchup metadata is now stored under live stream properties and survives playlist rewrite/output generation.
  - XMLTV `catchup-id` is now imported, merged and exported alongside programme data.
  - Reverse-proxied M3U outputs can now expose local Tuliprox catchup/archive URLs instead of leaking provider archive URLs.
  - Catchup URL templates now resolve indexed parameters and common player query forms such as `utc` / `lutc` and
    `utcstart` with `offset` or `duration`.
  - Native Flussonic archive playback supports HLS (`.m3u8`) and MPEG-TS (`.ts`) paths. This includes flat archive
    requests used by TiviMate and nested Flussonic archive paths.
  - Live M3U entries that provide `timeshift` without a separate catchup block now use that value as Flussonic-style
    catchup metadata instead of being rejected as non-live archive requests.
  - Archive timestamps are retained when Tuliprox follows same-origin child HLS playlists. Segment, key and
    initialization URLs are left unchanged apart from normal relative URL resolution.
  - Generated M3U playlists advertise the user's Tuliprox XMLTV endpoint through both `url-tvg` and `x-tvg-url` when
    server information is available.
  - Per-channel `#EXTVLCOPT:http-user-agent` values are imported and used for upstream HLS and MPEG-TS requests. The
    directive is only written to playlists that still contain direct provider URLs.

- **Per-User Output Clusters**: API proxy users can now be restricted to specific clusters on their assigned target via
  `output_clusters`.
  - Supported values: `live`, `vod`, `series`.
  - The filter is evaluated per user and limits which clusters are visible and deliverable for that account.
  - At least one cluster should be selected if you want an active restriction.
  - If no cluster is selected, the filter is treated as inactive and Tuliprox serves all clusters for that user.
- **Input Resolve Filter**: Added `resolve_filter` option to input configuration to selectively resolve only entries matching a filter expression.
- **Input Probe Filter**: Added `probe_filter` option to input configuration to selectively probe only entries matching a filter expression.
- **Soft Connections And Soft Priority**: API users can now be configured with `soft_connections` and `soft_priority`.
  - Soft connections allow a user to consume additional preemptible provider slots above `max_connections`.
  - `soft_priority` is only applied while a connection is using a soft slot; once a regular slot becomes available again, the running connection  
    is promoted back to `Normal` and uses the user's normal `priority`.
  - The soft-vs-normal classification is now preserved through provider-backed stream creation, HLS session handling, and shared live-stream reuse.
  - The Web UI user editor now exposes both soft connection count and soft priority.
  - The user DB schema is upgraded accordingly to persist the new fields.
- **Download And Recording Manager**: The Web UI download feature has been expanded into a provider-aware download/recording manager.
  - VOD, series and episode downloads now use typed transfer snapshots across REST and websocket updates.
  - Download state in the Web UI is websocket-driven after the initial snapshot instead of relying on repeated REST polling.
  - Live entries can be scheduled as recordings through an `ffmpeg`-based recording worker.
  - Download and recording tasks now respect provider capacity and join the normal priority/preemption model instead of bypassing provider limits.
  - Download snapshots and actions are integrated into RBAC through the dedicated `download.read` and `download.write` permissions.
  - Background fairness controls were added under `video.download`:
    - `reserve_slots_for_users`
    - `max_background_per_provider`
    - `download_priority`
    - `recording_priority`
  - Transient retries now use exponential backoff with jitter and an explicit retry ceiling via:
    - `retry_backoff_initial_secs`
    - `retry_backoff_multiplier`
    - `retry_backoff_max_secs`
    - `retry_backoff_jitter_percent`
    - `retry_max_attempts`
  - Transfer snapshots now expose `WaitingForCapacity`, `RetryWaiting`, `retry_attempts` and `next_retry_at`.
  - Waiting transfers stay cancelable/pausable while they are blocked on provider capacity or retry backoff.
  - The download scheduler and active worker now participate in config hot reloads and restart under updated `video.download` settings.
  - Corrupted persisted download state is renamed to a timestamped `*_corrupt.*.json` backup and no longer blocks server startup.
  - Playlist Explorer download and recording actions are hidden without `download.write`, and duplicate queue requests now return the existing  
    task instead of creating a second entry.
  - The Playlist Explorer now supports:
    - optional priority override for VOD/series/episode downloads
    - start time, duration and optional priority override for live recordings
  - Missed scheduled recordings are now terminalized during recovery/promotion instead of being replayed late.
  - Preempted or retried live recordings continue with the remaining recording window instead of restarting with the full original duration.
- **QoS Aggregation Persistence**: Added a new persisted QoS snapshot repository (`qos_snapshot.db` + `qos_snapshot_meta.db`) in the storage directory.
  These files are maintained automatically by the QoS aggregation worker and become part of the local persistent runtime state.
- **Stream History QoS Foundation**: Stream history now captures structured QoS-relevant stream lifecycle data for later  
  reliability analysis and failover preparation.
  - Added `connect_failed` as a first-class event type for startup failures before a stable session exists.
  - Added structured `failure_stage` classification (`admission`, `provider_open`, `first_byte`, `streaming`, `session_reconnect`).
  - Added `connect_failure_reason` for startup/admission failures such as exhausted user/provider capacity.
  - Added structured provider failure metadata via `provider_error_class` and `provider_http_status`.
  - Added stable stream identity fields for cross-run QoS aggregation:
    - `input_name`
    - `stream_identity_key`
    - `stream_url_hash`
  - Added shared-stream QoS markers:
    - `shared_joined_existing`
    - `shared_stream_id`
  - Stream disconnect history now stores meaningful `disconnect_reason` values:
    - `provider_error`
    - `provider_closed`
    - `preempted`
    - `session_expired`
    - `client_closed`
- **Connect Failure Recording**: Admission and provider-open failure paths now write `connect_failed` records into stream  
  history instead of only surfacing fallback responses.
  This includes exhausted user/provider capacity and provider-open/channel-unavailable style startup failures.
- **QoS Snapshot Aggregator**: Added a periodic QoS aggregation worker that reads stream history partitions and persists  
  compact QoS snapshots per stream identity.
  - Uses a dedicated B+Tree snapshot repository.
  - Maintains rolling `24h`, `7d`, and `30d` windows from daily buckets.
  - Runs outside the streaming hotpath and processes history incrementally in the background.
- **QoS Snapshot Tooling**:
  - Added `--dbq` to inspect the QoS snapshot database from the CLI DB viewer.
  - Added backend QoS snapshot read endpoints for summary/detail access.
  - QoS snapshot API supports both JSON and CBOR responses depending on the request `Accept` header.
  - The Web UI now shows QoS summary/detail data alongside stream history and requests QoS data via CBOR.
- **QoS Configuration**: Added a dedicated `reverse_proxy.qos_aggregation` configuration block to control the periodic aggregator.
- HLS session expiry now emits a disconnect history record with reason `session_expired`.
- A minimal stdout logger is now initialized at the very start of the process so that
  errors during path resolution and early startup are always visible in the console.
- **Stream History Writer Block Bounds**: Stream-history block headers now use the real min/max event timestamps of the  
  batch instead of assuming the first/last batch element is time-sorted.
- **CLI Viewer Testability**: The stream-history viewer no longer calls `process::exit()` internally; exit handling now  
  happens in `main`, making the path easier to test and reuse.
- **Admission Failure Deduplication**: Repeated admission failure response logic in `hls_api`, `m3u_api`, and `xtream_api`  
  has been centralized into shared helpers.
- **API User Network Access Restrictions**: API proxy users can now be restricted by source CIDR ranges and/or GeoIP country
  codes via `network_access`.
  - Matching any configured CIDR or any configured country is sufficient for access.
  - Network access checks are centralized in the API user request context so denied requests stop before endpoint handling
    or upstream forwarding.
  - Country-based checks require the GeoIP database. If GeoIP is unavailable, the secure default is to deny requests that
    did not match a configured CIDR.
  - Operators can explicitly opt into allowing this GeoIP-unavailable country-rule case with
    `reverse_proxy.geoip.unavailable_policy: allow`.
  - CIDR-only misses, unknown countries, and country mismatches still deny.
- **QoS Aggregation Efficiency**:
  - QoS snapshot listing does not rely on a full unbounded materialization path for filtered UI/API reads.
  - Current-day QoS rebuilds are skipped when the history day is unchanged.
  - Snapshot traversal APIs were reduced to a single repository traversal style to avoid duplicated code paths.

- **Connection Admission Rules**: Added configurable admission strategies to `reverse_proxy.stream.admission_strategies`
  that control how Tuliprox handles new stream requests when the user or provider connection limit is reached.
  - `evict_user_same_ip_oldest` — evicts the oldest active connection from the same user and IP to make room.
  - `evict_user_same_ip_latest` — evicts the newest active connection from the same user and IP to make room.
  - `evict_user_oldest` — evicts the oldest active connection for the same user, regardless of IP.
  - `evict_user_latest` — evicts the newest active connection for the same user, regardless of IP.
  - `grace_instant_stream` — grants a grace period and immediately starts streaming.
  - `grace_hold_stream` — grants a grace period but holds stream output until the grace check completes.
  - Strategies are evaluated in order; the first matching strategy wins and blocks later ones.
  - Configuration rejects obviously shadowed orderings where `evict_user_oldest` is placed before `evict_user_same_ip_oldest`,
    or `evict_user_latest` before `evict_user_same_ip_latest`.
  - `grace_instant_stream` and `grace_hold_stream` are mutually exclusive.
  - Grace strategies require `grace_period_millis > 0`.
  - Added comprehensive connection handling documentation covering failures, user-visible behavior, priorities, sessions, and reconnects.
  - Added two new runtime-flow handbook pages:
    - operator-facing current runtime flow
    - developer-facing runtime internals and activity flow
- **Session Handling Boundary**: HLS and catchup remain session-based for continuity and provider affinity, but regular TS/VOD/local playback is now
  enforced as socket-bound admission.
  - A second non-HLS socket now counts as a second user connection even for the same user, IP, and stream.
  - This prevents parallel TS/VOD sockets from being collapsed into one logical playback.
  - Soft connections still work normally: once `max_connections` is full, an additional socket may still be admitted as `Soft` when
    `soft_connections > 0`, and provider-side priority/preemption rules still apply afterward.
  - Admission-driven evictions now record the just-evicted session briefly so aggressive player reconnect loops cannot immediately evict the new
    winner back out again.
  - This is not a full user cooldown: reconnects still succeed when a hard slot or soft slot is actually free, and switching to another channel is
    unaffected.
  - For socket-bound TS/VOD/local playback, the anti-ping-pong protection uses a short same-user, same-IP, same-channel winner guard because those
    clients do not provide a stable reconnect session identifier.
  - HLS activity refresh and cleanup dispatch were moved off the request/drop fast path so activity updates do not block segment responses and
    cleanup events are not silently lost when queues are temporarily full.
- **Provider URL Selection Strategy**: Added `provider_url_selection_policy` to provider definitions in `source.yml`.
  - `resume_last_working` (default) — after failover, the provider continues using the last known working URL until it fails again.
  - `restart_from_first` — after failover, the provider always tries from the first URL on the next request.
- **Structured Error Types**: Replaced the old `TuliproxErrorKind`-based error model with a typed `TuliproxError` enum
  using `thiserror`. Each config domain now has its own variant (e.g., `ConfigStream`, `ConfigInput`, `ConfigSource`,
  `ConfigApiProxy`, `ProxyUser`), making error messages precise and traceable.
- **Web UI Landing Page**: Added `landing_page` setting to `web_ui` config to choose the initial view after login.
  Supported values: `dashboard`, `stats`, `streams`, `stream_history`, `downloads`, `users`, `config`,
  `source_editor`, `playlist_update`, `playlist_settings`, `playlist_explorer`, `playlist_epg`, `rbac`.
- **Stream Display Visibility Controls**: Added optional `web_ui.stream_info` config to hide selected fields in the
  active stream display.
  - Supported flags:
    - `hide_group`
    - `hide_ip`
    - `hide_country`
    - `hide_shared`
    - `hide_duration`
    - `hide_bandwidth`
    - `hide_transferred`
    - `hide_player`
    - `hide_user_comment`
    - `hide_epg`
  - If all flags are `false`, the config is treated as absent and the default view remains unchanged.
  - Hidden `epg` also suppresses the per-stream EPG fetch/display work in the dashboard.
- **Runtime Config Report**: Added opt-in startup dump of the complete effective runtime configuration.
  - `log.runtime_config_report_enabled` (default `false`) — enables the report.
  - `log.runtime_config_report_format` — `yaml` (default) or `json`.
  - Sensitive values (passwords, secrets, tokens, API keys) are automatically redacted.
  - Includes prepared `config.yml`, `source.yml`, loaded mappings/templates/api-proxy sections, and resolved paths.
- **CVD-Friendly Theme**: Web UI now includes a CVD (color vision deficiency) friendly theme option.
- **Stream View**:
  - Displays the user comment in the stream view.
  - Displays EPG information in the stream view.
- **Shared HLS Streams**
  - Added advanced video routing with HLS and TS support, including HLS provisioning polling and correct byte-range
    handling for TS output.
  - Introduced live HLS reverse-proxy caching with lifecycle scheduling, garbage collection, and improved demand/prefetch backpressure.
  - Added smarter HLS playback access/admission handling for consistent manifest responses.
- **IMDb ratings for VOD and series, with rating and vote filters.** Tuliprox downloads the official IMDb
  non-commercial ratings dataset into a B+Tree table (`imdb_ratings.db`) that is read only during a playlist update:
  loaded for that run, or queried on disk with `disk_based_processing: true`. It uses no memory between updates.
  It resolves the IMDb id of each movie and series from title tags, provider ids, TMDB ids or local metadata.
  Filters gain `Rating` (effective rating) and `Votes` (IMDb vote count), for example
  `Rating >= 6.5 AND Votes >= 5000` or `Type = movie AND (Rating >= 7 OR Rating IS EMPTY)`. The `rating_source`
  setting chooses whether the IMDb rating, the provider rating or a combination wins, and `replace_rating` writes
  the effective rating to the Xtream output. A manual update can be triggered via `GET /api/v1/imdb/update`, the Web UI
  button in the playlist update view, or the `update_imdb_ratings` MCP tool. The IMDb datasets are for personal and
  non-commercial use only. See [IMDb Ratings](docs/src/configuration/metadata-update.md#5-imdb-ratings-imdb).
  The playlist explorer shows the effective rating with its source; the detail panel shows the provider and the IMDb
  rating side by side.

## ⚙️ Optimizations 3.4.0

- **Leaner spool records for background `playlist.loaded` plugins.** A spool record now carries only the item fields the
  plugin receives, written positionally instead of as the whole item with field names, which shrinks the temporary spool
  file the update streams out.

- **Skip interning unique per-channel strings and trim freed heap after playlist updates.** Channel identifiers,
  names, titles, URLs, logos, stream icons and direct sources now use non-interning `Arc<str>` deserialization and
  construction, empty strings share a lock-free static `Arc<str>`, and glibc builds call `malloc_trim(0)` after
  post-update interner GC to return freed heap arenas to the OS.

- **Less memory while a target is persisted.** M3U and Xtream target databases are written straight from the sorted
  playlist instead of through an in-memory tree, and the sorted index is collected while the pages are written
  instead of decoding the whole file a second time. The target id mapping is read entry by entry into one compact map
  instead of loading the whole mapping file as a tree and keeping two maps with full records.

- **No full database re-verification on in-place writes.** In-place database writes (stream/series info resolves, probes)
  no longer re-verify the whole database file when its identity was already verified in this process.

- **`get_series` no longer decodes episode details for the list.** The series catalog list response only needs
  the series header fields. Reading stored series items now skips deserializing and interning season and episode details
  via a scoped decode projection, reducing response latency on large series catalogs. Xtream list endpoints are served
  from the memory cache when `use_memory_cache` is enabled, and the memory cache no longer holds series season/episode
  details (series info is read from disk).

- **Dependency updates.** `jsonwebtoken` 11, `quick-xml` 0.42, `tower-http` 0.7, `tokio-tungstenite` 0.30,
  `sysinfo` 0.39, `lol_html` 3, `lru` 0.19, `fancy-regex` 0.20 and `gloo-net` 0.7. The vendored `reqwest` moved to
  0.13.5 with the request-extension forwarding patch re-applied.

- **HLS cache usage scan runs at startup.** With a very large HLS cache the first segment fetch used to wait 2-3 seconds
  for the lazy full-directory scan. The existing cache garbage-collection task now runs the scan before its first pass
  (and again after a cache path change), and cancellation interrupts it. Switch staging also runs the scan before its
  per-attempt deadline starts, so it no longer counts against the segment timeout.

- **Shared table column metadata.** Column enums define stable IDs, labels, and display/sort behavior across Web UI
  tables. Metadata is memoized, header observers persist across renders, and layout drafts and validation avoid redundant
  clones and sets. Settings filenames build hash prefixes only when needed while preserving existing encoded names;
  subject validation and Bearer parsing reuse the common identity and authentication types.

- **The effective admission strategy list is carried as `Arc<[AdmissionStrategy]>`**: `GraceResolutionContext` is
  stored on `StreamInfo` and travels with every clone of it, so a `Vec<AdmissionStrategy>` field meant reallocating the
  list on each clone — and `get_effective_admission_strategies` handed back a fresh `Vec` that the context builder then
  cloned again. The list is immutable once resolved, so the context clone is now a refcount bump and the one allocation
  left is the `Arc::from` at resolution time. The strategy loop still takes a plain `&[AdmissionStrategy]`, reached by
  deref, so slicing the remaining strategies is unchanged.

- **Watch pattern matching walks the groups once**: matching re-tested every configured pattern per group inside a
  filter. It now walks the groups once and records which patterns hit — which is also what makes
  `playlist.watch.unmatched` possible.

- **Notification templates are resolved and compiled once**: `resolve_template` wrapped every template value in an
  input source and ran a full download attempt — once per message, per channel. A `file://` template was re-read from
  disk and an `http://` one re-fetched over the network for every notification, and an *inline* Handlebars string paid
  for a download attempt too. The source is now classified once (inline / file / URL), local files revalidate on mtime
  so an edit applies immediately, remote documents cache on a 5-minute TTL, and compiled templates are kept in a
  registry so rendering is no longer a re-parse. When a remote template cannot be refreshed the cached copy is served
  rather than silently degrading to the built-in text. Config validation can now compile-check a template body without
  sending, surfacing a malformed template at load instead of leaving a per-send error and a plausible-looking fallback.

- **Notification sends are concurrent and bounded**: the outbox awaited channels in sequence and the shared HTTP client
  sets no request timeout, so one webhook host that accepted a connection and never answered could stall every pending
  notification — including the recording ones the outbox exists to protect. Sends now run concurrently per channel with
  a 30-second request timeout. The channel set (and the `reqwest::Client` behind it) is built once and cached rather
  than reconstructed on every send.

- **Filtered event subscriptions**: every subscriber used to receive all event kinds and filter afterwards — after the
  broadcast channel had already cloned the message for it. A subscriber now declares a one-word mask and is never woken
  for what it did not ask for. The notification bridge is the first user: the four kinds it drops are the bulk of the
  traffic during a playlist refresh. The two largest payloads (the system-info and downloads samples) are carried behind
  `Arc`, costing a refcount bump per receiver instead of a deep copy, and the last subscriber standing pays nothing.

- **Event coalescing for payload-free nudges**: the recording-changed nudge is emitted from six routes, twice
  back-to-back where deleting a recording also changes the rules, and once per item in a bulk operation — each one
  making every Web UI session re-fetch the same snapshot. Nudges that carry no payload are now coalesced in a 250 ms
  window measured from the last admitted send, so a sustained stream is throttled to one per window rather than one per
  burst and a later user action always produces a visible refresh. An event carrying a payload is never coalesced,
  however repetitive, because a dropped tick loses the message it carried.

- **Static dispatch through the messaging, event and processing paths**: the notification layer's
  `Vec<Arc<dyn NotificationChannel>>` and its boxed future per send, the event sink, the metadata update sink, and the
  playlist-update bootstrap were all trait objects behind heap-allocated futures. All of them are now static: channels
  dispatch through an enum the compiler turns into a direct call, and the sinks are type parameters whose absent case
  is a zero-sized no-op that compiles away entirely. The send path allocates nothing, and emitting an event on the
  playlist pipeline is a direct call rather than a vtable hop. Same delivery semantics, same 46 messaging tests.

- **Playlist repository iterators no longer box**: the hottest traversal in the repository returned
  `Box<dyn Iterator + Send>` from three methods on a trait that is never used as a trait object, paying one allocation
  per call plus one uninlinable indirect call per playlist item — and the cluster skip-set filter boxed a second time on
  top. The adapter chains are replaced by named state machines and an enum per source kind, so a filtered traversal now
  allocates nothing at all. Two async methods drop `BoxFuture` for plain `async fn` at the same time.

- **One shared M3U/Xtream playlist backend**: the two raw-playlist iterators were transcriptions of one design — the
  same two read locks, the same blocking producer feeding a bounded channel, the same sorted-index reader — differing
  only in item type, storage subdirectory and error constructor. Those differences are now associated types and consts
  on a zero-sized marker, so 151 lines of duplicated logic became one implementation with entirely static dispatch. The
  one behavioural difference that was preserved rather than normalised (M3U holds its read lock for the consumer's
  lifetime, Xtream never did) is now named in the type rather than implicit.

- **Redundant `Arc` clones dropped from the Xtream per-item parse loop**: four fields wrapped a clone around an accessor
  that already returns an owned value, so each parsed Xtream stream paid four redundant atomic increment/decrement pairs
  on the playlist parse path. The workspace now has zero `Arc::clone(&x.y())` sites.

- **Typed field access on playlist item headers**: the mapper, sort and counter paths reached fields by string name,
  walking a chain of ~20 case-insensitive comparisons and returning an owned `Arc<str>` — so reading `chno` or `type`
  did a heap allocation *and* an interner write lock, on every read, per item, per rule. Field access is now keyed on a
  typed enum with a borrowing read that never forces an allocation, and mapper counter fields are parsed once at config
  load instead of re-parsed per channel inside the counter loop.

- **BPlusTree store path rewritten to stream to disk**: `BPlusTree::store` no longer buffers a full
  `Vec<[u8; PAGE_SIZE]>` (up to ~270 MiB for large playlists) before writing. A new `PageSink` hands out
  page ids and writes each finished page positionally to the destination file. Pages are written out of
  order — leaves are reserved before the overflow chains they point at — so positional writes are required.
  `verify_full` re-reads the file before it is published, catching any write-ordering bug. Peak RAM during
  store drops by the full `Vec` size; on a 70 000-entry playlist build this measured as ~270 MiB.

- **Per-batch commit on playlist import**: each `BATCH_SIZE` (1000) entries are now committed to the
  BPlusTree before the next batch is read. Previously the whole import ran inside one transaction and
  accumulated a `dirty_pages` map of every modified page between commits — bounded by total feed size.
  With per-batch commit, `dirty_pages` is bounded by `BATCH_SIZE` pages plus the size of one batch
  in flight. Wall-clock cost is one extra `fsync` per batch (~70 batches for 70 000 entries, ~7 ms
  total on SSD); peak RAM cost drops proportionally.

- **Positional file write helper**: new `write_all_at_offset` in
  `backend/btree/src/common.rs` mirrors the existing
  `read_exact_at_offset`. Uses `FileExt::write_all_at` on Unix and an explicit short-write
  retry loop on Windows. Previously a bug in this area would have left the database file
  silently truncated or scrambled; the short-write loop is the same pattern used by
  `read_exact_at_offset`.

- **Quick-XML read buffer pre-allocation**: `parse_tvguide` now starts its `Vec<u8>` with
  `with_capacity(64 * 1024)` instead of `Vec::new()`. The buffer is monotonically grown by quick-xml
  (it returns `&buf[start..]` between events; the caller does not clear it), and the largest single
  XML event in a typical XMLTV feed is a programme description that can grow to ~163 MiB. Starting at
  zero capacity triggered ~25 doubling reallocations along the way; starting at 64 KiB reduces
  the realloc chain and avoids the first costly zero-to-4 KiB jump. A regression test feeds a
  200 KiB programme description and asserts the parser still produces the expected events.

- **Stack-allocated JSON number parser**: `serde_utils::deserialize_number_from_string` previously
  called `serde_json::Number::to_string()` — a heap allocation per call. A new `StackNumber` (32-byte
  stack buffer) is filled via `fmt::Write` and then parsed in place. The 32-byte size is the
  maximum render of any `serde_json::Number` (`-1.7976931348623157e-308` is 24 bytes, so 32 leaves
  headroom); it deliberately takes `&Number` rather than `impl Display` to avoid being misused
  with a raw `f64` (whose `Display` impl writes 310 bytes for `f64::MIN` and would silently truncate
  to `None`). Affects every `EpgProgramme` field deserialized from `XtreamPlaylistItem` — measurable
  on a 70 000-channel feed.

- **UUID hashing skips the to_string allocation**: `generate_provider_playlist_uuid` and
  `generate_local_playlist_uuid` now use `PlaylistItemType::as_str()` (a `&'static str`) instead of
  `to_string()` (a fresh heap `String`). Same byte input, no allocation. A test
  (`item_type_label_is_hash_stable_against_display`) guards against a future `Display` impl that
  stops delegating to `as_str()` — the hash result is byte-equal to a hash built from the old
  `to_string()` form, so all existing persisted UUIDs remain stable.

- **Disk-based EPG processing (`disk_based_processing = true`)**: each EPG source's
  `EpgMergeAccumulator` now drains directly into a temp `BPlusTree` on disk via
  `finish_into_disk(path, source_priority, source_order)`, batched at 100 channels. The temp file
  is removed by a `DiskEpgSource` `Drop` guard, so a panic or early return cannot leak
  temp files. A `merge_epg_trees` function does the multi-way merge at the end with
  `O(n_sources + total_channels)` complexity (per-channel priority resolution inside
  `EpgMergeAccumulator::upsert_channel`). The previous loss of per-source priority in the
  wire-up (`set_attributes_if_preferred(0, 0, ...)`) is fixed: `DiskEpgSource` carries
  `source_priority` and `source_order`, and `merge_epg_trees` reads them. Behaviour is gated on
  `config.disk_based_processing`; when false, the existing in-memory `flatten_tvguide` path is
  unchanged. On a 70 720-channel feed this reduced the EPG-parse phase peak from ~340 MiB to a
  per-source-batch bounded value. Note: the final merged `Epg` still materialises a
  `Vec<Arc<EpgChannel>>` (the downstream consumers expect that shape); the constant-memory
  guarantee is on the write side only. A regression test for the wire-up path uses shared
  channel ids across two sources to exercise the priority-override `Occupied` branch and
  fails loudly if it ever breaks.

- **Readiness hot path trimmed for frequent polling**: `/ready` is typically polled every few seconds by load
  balancers. The member→group lookup table is now derived once when the source config loads
  (`SourcesConfig.group_lookup`) instead of being rebuilt on every request; the saturation check consumes an
  iterator of provider slots and accumulates the few groups in a linear `Vec` scan instead of allocating a
  `HashMap` per call; and the response is a typed `ReadyResponse` struct instead of a `serde_json::json!` DOM
  tree. The only remaining per-request work is the live connection walk, which cannot be cached.

- **Health banner render allocations**: provider rows now hold shared `Arc<str>` names instead of freshly
  allocated `String`s, and the saturation check iterates the rows instead of cloning them into an intermediate
  `Vec` on every render. Backend and frontend share one `CapacityGroup`/`build_group_lookup` implementation in
  the `shared` crate, so `/ready` and the banner can no longer drift apart in how they group inputs and aliases.

- **Keys-only B+Tree iteration; EPG status inspection no longer decodes every EPG channel.** `BPlusTreeQuery` gained
  `keys()`, an iterator that yields the keys in order without decompressing or deserializing values and without reading
  overflow pages (inline values are still checksum-verified). `epg_status` on the playlist items endpoint (and the MCP
  `query_playlist_items` tool) only needs the EPG channel ids and now collects them this way, instead of decoding every
  channel with all its programmes. That makes the call faster and shortens the time the EPG database read lock is held.

- **EPG scans are limited, cancellable and cached.** Full scans of a per-target EPG database (`epg_status` on the
  playlist items endpoint and the MCP `query_playlist_items` tool, and the EPG channel inspection behind
  `query_target_epg_channels`) now run at most two at a time; further requests wait without holding a thread or a file
  lock, so a burst of calls can no longer pile up blocking threads. A scan stops at the next entry when the client
  disconnects and then releases its slot and the EPG database read lock. The set of EPG channel ids used by
  `epg_status` is cached per EPG database (up to 8, the least recently used set is evicted) and reused until the
  database is rewritten, so repeated `epg_status` queries no longer rescan it. A cache hit is answered from the file
  metadata alone: it takes no scan slot and no file lock and does not open the database.

## 🐛 Fixes 3.4.0

- **Matchday no longer shows a tile in the source editor.** The plugin page stays in the menu; the source editor
  canvas no longer carries the Matchday frame.
- **Matchday help names the web UI setting for the channel binding.** The README, the plugin page and the empty
  channel view now say where to add matchday: **Sources**, input or target, **Managed channels**.
- **XMLTV channel order.** The Xtream and M3U guides from `/xmltv.php` declare all visible channels before the
  first programme. Multi-channel guides previously interleaved declarations with programmes, contrary to the XMLTV DTD.
- Plugin key-value stores write each value as one MessagePack binary instead of an array with one number per byte.
  Reading and writing large plugin state (Matchday's inventory and match reports) took about a quarter of the CPU
  time of a playlist update with Matchday; it is now a plain copy. Stores written before still read.
- **Matchday no longer holds up the playlist update.** A plugin can now run `playlist.loaded` in the background with
  `resources.playlist_loaded: background` in its manifest: the update streams the matched items into a spool file and
  goes on, without loading a disk-backed playlist into memory; the plugin's changes are ignored, and at most one pass
  per plugin and input runs, with the newest load waiting.
  Matchday uses it, so its inventory and stream matching (about two minutes for a large provider) no longer delay the
  update. When a pass changes the matches, Matchday queues one more update that builds from the stored playlists:
  the new `host-v1-3` `playlist_update` argument `stored_inputs: true` (SDK `jobs::queue_stored_playlist_update`)
  skips every provider download, whatever the input's `cache_duration`.

- **Less memory and CPU for large playlist updates.** The Xtream and Stalker EPG JSON parsers read through a buffer
  instead of one call per byte, the Xtream parser moves each cluster's channels instead of copying them, sorting
  reorders channels in place, and the string interner gives its table memory back after an update.

- **Matchday accepts UTC offsets as timezone and warns about a bad one only once.** `timezone` now also takes
  whole-hour offsets such as `UTC+1`, `GMT-5` or `+02:00` (fixed, without daylight saving time) besides IANA names
  like `Europe/Berlin`. A value that is neither is logged once per plugin call instead of for every event, and the
  message names both accepted forms.

- **Drag and drop reordering behaves the same in every list.** The category order of the user bouquet editor, the
  table column settings, the playlist explorer group order and the failover group member table share one
  implementation: the grabbed row follows the
  pointer, the list scrolls at its edges, Escape restores the previous order, and Space/Enter plus the arrow keys
  reorder with the keyboard. The drag handle of the category order now uses the normal icon color.

- **Disabled, banned or expired API users could sign in to the Web UI.** With `user_access_control: true` the Web UI
  sign-in and token refresh now check the API user's `status` and `exp_date`. After a correct password the sign-in
  page shows why the account is refused (expired, disabled, banned, not active yet, or unavailable because of a
  broken plan or filter). Tokens issued before the account changed are rejected on every Web UI and Player API route.
  A broken plan or filter refuses sign-in even with `user_access_control: false`, as it already blocked streaming.

- **HLS AES-128 key fetch could deadlock the session.** Building the key request held a session read lock while it
  requested a second one. When a writer queued between the two, the key fetch, the segment fetches waiting for the
  key and the writer blocked each other: the first manifest of an encrypted stream hung until the lease ended and
  returned `404`. The request now reads the session once. This also fixes the intermittent CI failure of the
  `encrypted_media` lifecycle test. Six more places that kept a lock guard alive while waiting for another lock
  (HLS manifest admission, segment repair, segment watchdog stats, DVR recording control, recording queue check,
  Plex connection cache) now release it first.
- **Saving the user bouquet no longer clears the bouquet of the other output tab.** The Web UI sent an unrestricted
  bouquet for an Xtream or M3U tab the user had not opened or changed, which removed the stored selection of that tab.
  Save also does nothing until the categories have loaded.
- **Plugin failover groups keep their channel number.** A failover group whose members share a key set by a plugin or
  by `@failover_group` now keeps the first non-zero channel number of its members. Before, every group reset the
  number to 0, so the numbers Matchday assigns never reached the playlist. Automatic and manual groups still get their
  numbers from the target numbering after sorting.
- **Matchday feed separation labels the channel names.** With `lifecycle.feed_separation.enabled`, the home and away
  channels of a game got the same name because `label_style` was never applied. The name now gets the suffix `(<label>)` per
  `label_style` (`team_name`, `short_name`, `home_away`), unless the name template already uses a feed variable such
  as `{feed_team}`.

- **Manual redirects now re-select cookies on every hop.** Manual redirect loops in core HTTP downloads, HLS manifest
  fetches, and HLS resource fetches previously kept the entry `Cookie` header unchanged on same-origin redirects and
  ignored `Set-Cookie` headers on redirect responses. Each request now maintains an origin-bound redirect cookie jar
  that records redirect `Set-Cookie` headers, re-evaluates cookie path, expiry, and `Secure` rules for the target URL,
  and preserves configured cookies across same-origin hops.

- **Managed channels of inputs with `provider://` URLs were rejected.** The host accepted only `http`/`https` stream URLs
  from managed-channel plugins, so Matchday failed with `managed channel URL must be HTTP(S)` on every input that uses
  a `provider://<name>` URL and its channels never reached the playlist. `provider://` URLs with a provider name are
  now accepted and resolve like every other item of the input. The error names the rejected scheme.

- **Matchday leagues with an underscore in the code could not be saved.** The settings form offers ESPN leagues such
  as `eng.league_cup`, `ger.dfb_pokal` or `esp.copa_del_rey`, but the settings schema allowed only letters, digits,
  `.` and `-` and rejected them (`must match the pattern`). The plugin dropped such codes as well, from `leagues`,
  `sources[].leagues` and the `league` parameter of its RPC calls. Underscores are now accepted everywhere.

- **Matchday league filter unreadable in dark themes.** The open list of the league select in the Matchday report
  used the browser's white popup with the theme's light text. The options now use the theme's page colour and text.

- **Failover groups: channels missing in "Add channels" (#1020).** **Add to failover group…** searched the candidate
  catalog by the channel title and ticked the channel only on the first result page, so channels with common or empty
  titles were not shown. It now looks the channel up by input and stream id, pins it above the results and reports
  when the channel is not in the catalog. The candidate search also matches the channel name and the exact stream id
  and lists exact title or name matches first.

- **Matchday pauses ESPN requests when ESPN asks for it.** An HTTP 429 was retried at once up to three times per URL,
  for every URL of a refresh run. Now a 429, or 403 answers from three different leagues in a row, starts one
  plugin-wide wait (the `Retry-After` value, or 5 minutes doubling up to 6 hours); one league that answers 403 no
  longer holds back the others. The wait is kept across runs and restarts, the run keeps the cached days and reports
  `espn backoff until <time>`.

- **Xtream provider field variants on bulk and detail payloads.** Bulk `get_vod_streams` / `get_series` and detail
  `get_vod_info` / `get_series_info` responses (including seasons and episode metadata) now accept `tmdb_id` / `tmdb`
  and `release_date` / `releaseDate` / `releasedate` / `air_date` variants with canonical precedence, blank/null
  fallback, and unchanged positional B+Tree storage and canonical Xtream output field names.

- **Bundled plugins keep their approval after an update.** Plugins shipped in `/app/plugins` are rebuilt on every
  release, which changed their `plugin.wasm` hash and put them back to `pending_approval`. Once approved, a bundled
  plugin now re-pins automatically when an update only replaces `plugin.wasm` or removes capabilities, keeping its
  recorded MCP and origin settings. A new capability still waits for approval. Plugins from other directories, uploads
  and marketplace installs keep their existing pin checks.

- **Xtream timeshift error responses for M3U HLS archives.** An expired user or a denied request on an M3U HLS
  archive received the MPEG-TS style error answer, because the HLS decision used the client's `.ts` extension before
  the archive URL was resolved. The archive is now resolved first.

- **Explorer group order hardening.** Comments inside the stored Explorer rule (between or after the group names,
  or in a rule that is rewritten), a no-op save on an unsupported
  layout, a failed read-back after a write error, names like `Sports !HD!`, and apostrophes in plain YAML values
  (`family's.m3u`) are handled correctly; bulk edits keep committed overrides when the group placement fails and
  offer a retry of the placement only.

- **Channel switch with instant grace answered 503.** With `grace.mode: instant`, a channel switch of a user at the
  connection limit got `503` instead of replacing the running channel: a refresh of the new session at the limit
  marked its grace as exhausted, and the stream registration then rejected the session. A grace-active session now
  keeps its grace permission until the grace window resolves.

- **Playback session fences for concurrent requests.** A request that lost a race against a newer request of the
  same session (channel or member switch, playback id replacement) no longer overwrites or ends that session: a
  rejected catch-up refresh keeps the winner's session and provider reservation, a failover group member bind writes
  member, provider and URL in one fenced step, shared streams and direct VOD answers check the same fence, and a
  shared join of a session bound to a group member is accepted. The slot that a playback id replacement frees is kept
  for the reconnect instead of being given to a soft stream first.

- **Explorer group placement keeps stored groups.** The automatic placement of a new group after a bulk edit kept
  only the groups visible in the catalog and dropped other stored names from `source.yml`; it now keeps every stored
  group in its order and moves an already stored destination group below the selected group.

- **Container extension ledger survives read errors.** A ledger file that could not be read (for example a
  permission error) was replaced by an empty ledger in the next sampling run; that run is now skipped and the learned
  extensions stay. A damaged file still starts a new ledger.

- **Direct live streams start at once again.** Since the live edge trim, every live MPEG-TS stream was held until
  the provider's start-up burst was over (up to 5 seconds), which slowed down channel switching. The start trim now
  applies only to shared live streams and failover groups; a direct stream passes through immediately and keeps the
  provider burst, as before. `shared_burst_secs` keeps controlling joins, shared starts and group switches.

- **Xtream timeshift for M3U inputs follows the playback provider.** The Xtream timeshift bridge built the archive
  URL from the first provider URL and the stored generated Flussonic archive template, so it ignored provider
  priority and failover. It now resolves the archive through the playback provider like the M3U catch-up route:
  the preferred mirror serves the archive, and a failing mirror fails over to the next one. Explicit catch-up
  sources keep their destination.
  HLS archives requested through Xtream timeshift now also use the HLS session handler; the playback extension
  was computed as `..m3u8`, so such archives fell back to a plain playlist rewrite.

- **User category selection no longer loses groups after a target bouquet change.** A user's Xtream category
  selection matched categories by id. A group that a target bouquet removed for one update received a new id when
  it came back, so it disappeared for the user until the selection was saved again. The selection now matches by
  category name; stored selections work unchanged. A client request with a `category_id` outside the user's
  selection now returns no entries instead of bypassing the selection.

- **Provider ratings outside 0 to 10 no longer become the effective rating.** Negative ratings or ratings above 10
  from the provider are ignored for the effective rating (filters `Rating`, `@rating`, sorting, `replace_rating`
  output and the Web UI explorer rating badge); IMDb can still supply one. The raw provider `rating` field is
  passed through unchanged. A rating override of `0` clears the provider rating; another value outside 0 to 10 is ignored.
  The rating source documentation no longer claims a TMDB rating fallback for Xtream and M3U items. The Xtream
  series info `year` now uses the same year rule as `@year` (for example `01.05.2024` gives `2024` instead of
  `105`).

- **Recording database from earlier releases opens again.** The Xtream VOD ids for recordings added two fields in
  the middle of the stored recording library entry. The recording database stores fields by position, so tuliprox
  read the state of every existing entry as one of the new fields and refused to start with
  `failed to open the recording repository: invalid type: string "Completed", expected a boolean`. The new fields
  are now stored at the end, and optional fields are always written. Entries written by releases before 3.3.206 and
  by 3.3.206 to 3.3.209 both load unchanged; every entry is written in the new layout on its next change.

- **Generated bounded Flussonic archives follow playback providers.** Generated bounded Flussonic archive templates
  of an M3U live entry mapped to a playback provider now use that provider (priority and failover) instead of the
  mirror captured at import; explicit catch-up sources keep their destination.

- **Playback-provider HLS keeps a single base path for alias accounts.** When a playback provider URL has a path
  (for example `http://cdn.example.com/media`), the HLS origin URL of an alias account repeated that path
  (`/media/media/...`). The base path is now removed from the account URL before the provider expands it again.

- **Proxied Low-Latency HLS playlists no longer promise blocking reloads.** A provider playlist with
  `#EXT-X-SERVER-CONTROL:CAN-BLOCK-RELOAD=YES` was passed through unchanged, but the `_HLS_msn`/`_HLS_part`
  directives of the player never reached the provider, so a blocking reload returned at once without the requested
  part. Proxied playlists (regular and shared HLS cache) are now served as regular HLS: part, preload-hint,
  rendition-report and part-inf tags are removed and `#EXT-X-SERVER-CONTROL` keeps only `HOLD-BACK`.

- **New viewers of a shared live stream start close to live.** A viewer joining a shared MPEG-TS stream received the
  whole burst buffer from its oldest byte and played 20-30 s behind live (12 MB at HD bitrate). The viewer now starts
  at the newest keyframe that arrived at least `reverse_proxy.stream.shared_burst_secs` (default `3`) seconds ago,
  so playback begins at once with a short prebuffer, typically 3-5 s behind live. Streams without detectable keyframes
  use the arrival time alone. `shared_burst_buffer_mb` keeps the buffer size and the reserve for slow viewers.

- **Live streams start near live despite the provider's start-up burst.** Many providers send 15-25 s of media within
  the first one or two seconds of a connection. The first viewer of a live MPEG-TS channel (shared or direct) played
  that whole burst and stayed 18-21 s behind live, and each failover switch passed the new member's burst on as
  well, so the delay grew with every switch (66 s after three switches). tuliprox now holds the start of a live
  stream and of every member spliced in on a switch until the burst is over, measured on the stream's PCR clock, and
  starts at the newest keyframe at least `reverse_proxy.stream.shared_burst_secs` behind the newest media. The value is
  a target, not a maximum: the delay stays at about `shared_burst_secs` plus one keyframe interval, also after
  switches, and a stream without detectable keyframes or a hold that reaches its limit can start farther behind. With
  a bursting provider the first picture comes about 0.5 s later; without burst the stream starts at its first
  keyframe, as fast as before.
  `shared_burst_secs: 0` keeps the previous behavior.

- **HLS start keeps its provider binding between segment retries.** When the first segment of a new HLS start failed
  and waited for its retry backoff, the start window and the 3T protection could both expire while no origin request
  was active. tuliprox then released the account binding, and the waiting player got an error instead of the
  manifest that the retry published. While the start has not delivered media and still has render-window work queued
  or in flight, the binding now stays.

- **HLS start fallback answers 503/502 instead of 404.** When a canonical HLS start fell back to channel-unavailable
  without a usable custom video, tuliprox answered HTTP `404 Not Found`, so players treated a channel that was still
  starting or had failed to start as missing. A start that is still open now answers `503 Service Unavailable` with
  `Retry-After: 2`. A failed or exhausted start answers `custom_stream_response_error_status` (default `502`). A
  configured `channel_unavailable` custom video still plays as before.

- **Network rules of playlist users apply to the Player API.** `network_access` (allowed networks and countries) was
  checked on playlist, stream, HLS, and HDHomeRun routes, but not on token sign-in, refresh, or requests with the
  token. A client outside the allowed networks could sign in and use `/api/v1/me`, the event WebSocket, recordings,
  user settings, and MCP. All of these now answer `403`.

- **Every Web UI form field has a help text.** About 115 fields showed "No dedicated explanation is available for this
  field yet." They now explain their meaning, values and defaults in all six languages. Fields whose help was looked
  up by the translated label text (so it depended on the UI language) now use a stable help id.

- **The default `episode_pattern` now groups recordings without metadata.** For recordings without channel, title, or
  series name, the folder name is taken from the filename with the episode marker removed. The default pattern has no
  group named `episode`, so nothing was removed and every episode got its own folder. The filename is now cut before
  the whole match when the pattern has no `episode` group; patterns with that group behave as before.

- **Legacy plans are validated before they move to `plans.yml`.** Plans still embedded in `api-proxy.yml` were copied to
  `plans.yml` and applied without validation. An invalid plan (for example `recording_quota: 0`) was active for one
  run, and on the next start the invalid `plans.yml` left every API user without plans. Invalid legacy plans are now
  rejected with an error; `plans.yml` is not written and the legacy block stays in `api-proxy.yml` to be fixed.

- **HLS group failover no longer blocks itself on its own previous origin generation.** When a shared HLS session
  rebound to a new member while fetches of its previous generation were still running, the new generation was refused
  as if another owner held the account. The handoff then skipped that member and the viewer could get manifest `503`
  responses for several seconds. The new generation of the same session now waits up to five seconds for the previous
  one to drain; a foreign owner is still refused at once.

- **Content filtering for failover member VIDs now evaluates the group entry.** Previously, resolving synthetic member virtual IDs
  in M3U playlists, Xtream endpoints, timeshift requests, and HLS sessions evaluated content filters against the synthetic
  member item rather than the parent failover group. All member resolution paths now evaluate `allows_content` and
  `allows_item_type` against the group playlist item, ensuring channels hidden from a user cannot be accessed through direct
  member IDs (returning `404 Not Found`).

- **Overlapping HLS segment fetches on an admitted account are no longer refused.** When the provider lease of an
  admitted live HLS binding was not yet in its HLS start or confirmed state (for example right after a group member
  switch), only the first segment operation got a work right. Its siblings failed at once with
  `ProviderUnavailable(Unavailable)` and the viewer saw an unavailable slate or a 503. In that lease state, sibling
  operations on the same admitted allocation now share the outstanding work horizon and cannot extend it, so they
  hold no additional capacity on limited accounts. When no work right is outstanding, the next operation starts a new
  horizon, and a sibling right that lapses during a fetch is renewed on the same binding. Foreign owners, stale binding
  tags, expired normal reservations and deadlines in the past are still refused. A refusal after admission now logs
  whether the binding tag was missing or the work right was denied.

- **New HLS viewers start on two ready segments while the tail segment retries a gateway timeout.** When the third
  segment of the entry window is being retried after an upstream HTTP 504 and the two preceding segments are ready,
  the entry playlist offers the two-segment prefix instead of waiting for the retry. Active viewers keep their full
  timeline. A manifest refresh that replaces the segment URL clears the timeout evidence of the old URL.

- **Manifest recovery revisits the pinned primary endpoint of a `restart_from_first` provider.** After a full
  observation burst on a mirror whose timeline did not qualify, the first reduced retry probes the pinned primary
  endpoint once, within the existing deadlines. Nested provider failover is disabled for that probe. The probe and the
  bound mirror request run concurrently: a slow or hung primary delays the mirror result by at most one retry
  interval, and a discarded mirror error no longer ends the start attempt. If the primary fails or times out, even
  with a permanent status such as HTTP 404, the same retry still uses the bound mirror result.

- **New HLS viewers start after an expired origin head.** While the origin path is degraded, an entry window is admitted
  when its contiguous ready media (the visible window plus the ready reserve segments behind it) exceeds the recovery
  budget, for any origin window length and independent of why the previous segment is missing; startup admission
  measures the degraded reserve from the start sequence the lease's first request uses and from the playback position of
  a lease that resumes its playback. The reserve segments still missing for that budget are fetched at render-window
  priority, unless one of them failed permanently. A missing middle segment, a stale revision or a key change still blocks
  this start.

- **First segment requests after a physical readmission share the accepted start window.** A new physical handle on a
  live HLS account carries the remaining accepted startup reservation of the same binding, so overlapping first-media
  operations are not refused locally. The reservation never outlives the original window.

- **A returning viewer accepts an advancing origin window with changed segment bindings.** On an authorized readmission,
  or on a new access with a stale entry window during the soft overlap interval, the pinned origin may commit a
  separate timeline after the new media is fetched, hashed and checked for compatible tracks. Published revisions stay
  available to existing readers. Ordinary refreshes, replayed payloads and incompatible tracks are still rejected.

- **HLS cache inventory is collected in one blocking scan.** Counting committed revision files no longer issues one
  asynchronous filesystem call per directory entry, and a cancelled scan discards its partial total.

- **Legacy HLS group failover keeps the client timeline when the backup member answers with a master playlist.**
  After a switch to a member that returns a master playlist, the first child media playlist now continues the client
  media sequence after the last served segment and inserts `EXT-X-DISCONTINUITY`. Before, the client saw a jump of
  thousands of sequence numbers and skipped the backup stream. Concurrent playlist requests of one legacy group session
  no longer overwrite each other: the timeline is planned and stored in one locked step, a member switch publishes its
  binding, timeline marker and switch accounting together, and a response from an older session snapshot is answered
  with a retry instead of being served with a rewound or re-tagged media sequence.

- **Group sessions switch member on the guaranteed playback reserve, not only on member health.** A cached HLS group
  session now hands its bound member over when the guaranteed reserve of the controlling active viewer drops through
  the startup window (three target durations, or the whole playlist if it is shorter), while the origin path is
  degraded or after the reserve fell although the player kept playing. A viewer without a playback position, or without
  a media request for three target durations, does not drive the switch, and no switch is requested while a member
  handoff is running. The switch is requested before the player sees a previous-window 503. A local cache or capacity
  bottleneck does not switch on its own. Sessions waiting for this instant hold no reevaluation task slot.

- **Active HLS live window keeps advancing while the origin tail is slow.** The active playlist window no longer
  requires the newest, not yet fetched origin segments. Trailing segments that cannot be rendered yet are left out and
  stay requested until they can be rendered, so segments that already arrived are published. Before, a slow origin
  froze the playlist until its validity expired and the player received HTTP 503 before a group failover could deliver
  the backup member.

- **Catchup resource retry preparation retains bounded work ownership.** Catchup preparation now acquires bounded
  retry work across attempts without provider reservation, preventing idle lifecycle handling from detaching the
  session between attempts.

- **Fresh catchup manifest can retry after segment readiness failure.** Catchup startup admission now permits a current,
  nonempty snapshot when its commit is strictly newer than the recorded media failure, allowing the session to fetch the
  media needed to recover.

- **Clean catchup media EOF clears segment readiness degradation.** Successful catchup segment downloads now reset
  segment readiness failure condition back to progress expected only after clean EOF of the media resource.

- **First short Live manifest 5xx defers terminal fallback.** A temporary HTTP 5xx error on the first shared manifest
  attempt of a healthy Live session with a retry delay of at most 250 ms no longer commits the terminal "channel
  unavailable" fallback and does not mark the session as degraded. The scheduled retry gets a chance to restore
  progress; a failed retry records the degradation with the normal policy.

- **Hard initial manifest failure releases unstarted provider account binding.** Terminal failed startup attempts
  without active live playback now release their account binding when no segments exist, allowing re-entry to select
  another configured alias instead of exhausting provider connection limits.

- **Exhausted manifest refresh triggers member failover instead of terminal state.** When an active HLS group member's
  manifest refresh fails persistently (such as repeated HTTP 503 errors or an origin manifest that freezes and stops
  advancing segments), the failure reports to member health immediately once the retry budget is exhausted, initiating
  a member handoff rather than committing a terminal outage.

- **Terminal availability commit deferred while a member handoff runs.** Post-refresh availability reevaluation no
  longer commits a terminal state while an active member handoff is in flight; the reevaluation re-checks after the
  handoff finishes, preserving bounded outage handling if all members are exhausted.

- **A failing HLS group session tries the next member before it ends.** When the shared cache is about to end an
  active group playback and no member switch was triggered (for example a timeline conflict after segment `503`
  errors), Tuliprox first requests one switch to the next member. The playback ends only when that switch fails too.
  The switch is requested while the player's buffer still covers it, and the checks while a switch runs back off
  instead of repeating at once.

- **A member switch is no longer blocked by a failed segment of the previous member.** A segment of the old member that
  failed and was never sent to a player blocked the new member's playlist when the new member's window did not
  contain it. The player then saw no new media, and Tuliprox switched back to the failing member.

- **`same_source_retries` performs a real same-member reopen before moving to the next member.** During runtime
  failover of a member that played stably, `RetrySame` now performs a real same-member refresh under the in-flight
  guard; if that refresh fails, the handoff proceeds directly to the next member within the same handoff.

- **Legacy stale child playlist URLs after a member switch are served from the new member.** In legacy (non-cached)
  HLS group playback, players that continue polling child variant URLs sealed with the previous member are served the
  newly selected member's media playlist (matched by bandwidth or first variant) rather than being rejected with 404.
  This also applies when the new member is a Stalker member: Tuliprox resolves a fresh link for it, and when both
  members use the same provider. Cookies the provider set on the master playlist are kept for the session.

- **Provider response debug log formats URLs as strings for sanitizing.** Upstream response debug logging now formats
  `reqwest::Url` via `Url::as_str()` before passing it through `sanitize_sensitive_info`, ensuring sensitive tokens in
  path segments are correctly redacted.

- **Shared HLS cache fetches a new segment at once.** The retry jitter of segment and map fetches also applied to the
  first attempt, so about half of all segment fetches waited up to 100 ms before their first request. Jitter now only
  spreads real retries.

- **Stalker members of failover groups play on the shared HLS cache.** A Stalker member has no stored stream URL, so
  every playlist refresh of its shared cache session answered `503`. The session now reuses its resolved link and
  resolves a new one for the session's account only when none is stored.

- **Shared HLS cache accepts a live single-variant master playlist.** A live origin that answers with a master
  playlist holding one variant was rejected (`segment_uri_without_extinf`); the cache now follows the variant like the
  start probe does.

- **HLS failover group members get QoS values.** Start probes, probe failures and playback of a native HLS member are
  written to that member's stream history, so `qos_24h`, `qos_7d` and confidence are no longer empty for HLS members.

- **Mapping scripts accept `@failover_group`.** `@failover_group = "..."` and reads of the field failed to parse,
  although the failover group docs describe the field; `""` keeps a channel out of auto grouping.

- **Nested M3U live stream endpoints resolve failover group and member channels.** Group and member virtual ids
  resolve on `/m3u-stream/{user}/{pw}/{stream_id}/{file}`, live files play with group failover, and archive and
  catch-up requests use the group member that holds the archive.

- **Shared HLS cache sessions re-probe degraded or failing origins on reconnect.** Cached HLS group entry start checks now verify that
  an active session has committed origin manifests without consecutive refresh failures and without origin path degradation or publication lateness
  before skipping the probe.

- **Shared HLS cache delivers the selected failover group member.** For failover groups, shared-cache manifest access
  previously fetched the representative member's origin URL while using the selected member's provider account. It now
  delivers the selected member's stream URL and preserves its upstream user agent.

- **Failover groups support start failover for fresh live HLS entries.** A fresh live HLS entry for a failover group now
  checks the selected member's manifest and fails over to the next member on HTTP errors, timeouts, or invalid or empty
  playlists (matching MPEG-TS). Start only; no switch during playback; segments and encryption keys are not checked.

- **Live HLS entries with a member channel ID use group failover.** Opening a fresh live HLS stream using a failover
  member's channel ID now uses group failover with that member preferred, instead of serving the member as an isolated
  single channel.

- **HLS panel provisioning for a failover group catch-up entry reserves the account with catch-up selection.** Virtual-entry
  provisioning for a catch-up or archive poll on a failover group or member channel now derives archive selection mode
  and avoids failing over across non-archive members.

- **Dependencies updated, including `zip` 9 for a high-risk vulnerability.** Plugin package extraction keeps all its
  path, size and symlink checks. Random IVs come only from the operating system RNG; the YAML pre-check of user
  settings uses the parser bundled with `serde-saphyr` instead of a separately pinned copy. An unquoted `.inf`,
  `-.inf` or `.nan` in a config or data file still loads as text, as before the update.

- **The playlist explorer lists channels again.** Since the stale-target notice wrapped the explorer, its group and
  channel area had no height and stayed empty for every target. When filters hide every entry, the explorer now
  says so and offers "Reset filters". The Live/VOD/Series counts use the strongest text color of the theme.

- **Plugins page: custom plugins directory and save button.** The "Updates" card edits `plugins.directory`, labelled
  as the directory for your own installed and uploaded plugins, shows the effective search directories (bundled
  first, custom last) and becomes read-only when `plugins.directories` or `TULIPROX_PLUGINS_DIRS` override it. A
  changed directory reloads the plugins without a restart. The save button is a normal button on the right,
  highlighted while there are unsaved changes.

- **Source editor: managed channels get their own page.** The section is shown only when an enabled plugin
  provides managed channels or the target/input already has managed channels, instead of a permanent hint on the
  main page. The failover page of a target has a "Failover" heading, and failover entries use the new Failover
  icon.

- **Active Streams shows the active failover member from the start.** A plain TS stream of a failover group has no
  session, so the chosen member was only shown after a manual switch. The binding now waits for the stream and the
  card shows "Active source" and the check mark at once.

- **The internal stream endpoint uses failover groups.** A group channel opened with "Copy Webplayer Url" played only
  its first member, without failover or manual switch. It now uses the group runtime like the Xtream and M3U client
  routes. Recordings that hold a pre-acquired provider connection keep their single input.

- **Videos with an HLS URL stay videos.** An item without a numeric provider id and with an `.m3u8` URL became a
  live HLS channel, also when it was a video. YouTube uploads resolved by yt-dlp were listed as live channels. Only
  live items are refined to HLS, DASH or unknown live.

- **The provider explorer lists plugin inputs.** It answered "Invalid Arguments" for plugin inputs and the Web UI
  showed "Select a playlist". Plugin inputs are read like M3U inputs, and a failed request shows an error.

- **Table action and selection columns have no header, but a name in the column settings.** The column settings
  listed the selection column of the explorer without a name. Every column now needs a label, checked at compile
  time. The empty Streams list shows a text, and the youtube-input cache TTL label is no longer cut off.

- **A failed input is fetched once per update run.** When several sources share an input and its fetch failed, every
  further source asked the provider again in the same run. Each source could then see a different playlist, and a
  plugin input such as youtube-input repeated its YouTube requests. Later sources now get the first failure without a
  new request. The same applies to M3U aliases; the next update run fetches them again.

- **A refused Xtream account hands the playlist download to an alias in the same update.** When the login reported the
  account as banned, disabled or expired, the update failed and only the next update used an alias. The update now
  continues with the next usable alias, also when the login answers HTTP 401 or 403. An unreachable provider or a
  server error does not switch accounts.

- **An update card shows the result of its own input.** After an update run, every input card showed the result of the
  whole run, so an input that loaded without errors showed "Failed" when another input of a shared target failed. The
  card now shows "Queued" and "Updating" for the run and afterwards the result of its own input.

- **The playlist update card says why an input failed.** "Run details" showed only "Input update failed." (once per
  affected target). The card now shows each detail once and adds the reason of the first error, with credentials
  masked, for a failed or partial input. The progress event carries it as `failure_reason`.

- **Plugin approval dialog:** version and plugin id no longer run together in the title.

- **youtube-input names Invidious instances that refuse the video API.** Public Invidious instances
  usually block the API the plugin needs. The input form's **Check** button now asks each instance for a video instead
  of its status page and reports `refuses the video API`; a fetch whose instances all refuse fails with that reason
  instead of a generic error. The plugin documentation explains why and how to run your own instance.

- **An input with aliases can be saved without a main account.** Leaving `url`, `username` and `password` of an
  Xtream (or M3U/Stalker) input empty while aliases exist was rejected as "url for input is mandatory". Such an input now
  works like a batch input: its first enabled alias becomes the main account. A partly filled main account still needs
  all three fields.

- **Channels with a `+` suffix are no longer treated as the same channel.** Deduplication and failover grouping
  dropped the `+` when they built the match key, so "Viaplay TV" and "Viaplay TV+" (or "RTL" and "RTL+") were merged.
  `+` is now part of the word.

- **Web auth no longer floods the debug log.** The permission lookup that runs on every Web UI request logs at `trace`
  level instead of `debug`.

- **The "Pending approval" plugin pill is readable on hover.** The inverted pill used a translucent text color on the
  solid warning color; it now uses a dark text color in every theme.

- **`.yaml` files in watched config directories now trigger a hot reload.** `mapping_path` and `template_path`
  directories were loaded with `.yml` and `.yaml` files at start, but the file watcher only reacted to `.yml`, so a
  `.yaml` file in `mapping.d` or `template.d` was never hot reloaded.

- **Hidden files and editor temporary files in `mapping.d` and `template.d` are skipped.** Files starting with `.`
  and names ending in `~` or `.swp` are no longer read as mapping or template files, so a half-saved editor file no
  longer breaks a reload.
- **A plugin shipped in the plugins directory can be approved from the Web UI.** A package placed in
  `<config dir>/plugins/<id>/` without a config entry, for example one shipped inside a Docker image, showed
  **Pending approval** with no way to review or approve it. The chip now opens the capability review as **Approve plugin**,
  and approving pins the installed package in place. A plugin that changed on disk since
  an earlier approval shows the added and dropped capabilities. `GET /api/v1/plugins/{id}/staged` returns the review of the installed
  `pending_approval` package when nothing is staged, and answers `409` instead of `404` for an installed plugin that is
  not waiting for approval.

- **Library extensions are matched in any notation.** Entries in `library.supported_extensions` such as `.mp3`, `MP3`
  or ` mp3 ` are normalized to `mp3`. Before, an entry with a leading dot or spaces matched no file, so the scan found
  nothing for it. Local `.mp3` files are now served as `audio/mpeg`.

- **Local library files stream when the scan directory is a symlink.** The stream check compared the resolved file path
  with the unresolved scan directory path, so every file below a symlinked scan directory returned `403 Forbidden`.

- **The override dialog shows the right channel for M3U items in Xtream targets.** M3U items whose stream URL has no
  numeric id (for example HDHomeRun `.../auto/v5.2`) are stored in Xtream targets with provider id `0`. All of them
  shared one override key, so the dialog showed the processed values of another channel. The key now comes from the
  original input stream id. The explorer list now also uses this key, so saved overrides of these channels show and
  apply. Override keys also stay correct when a target mapper rewrites the URL or id.

- **The input playlist explorer gives every M3U channel its own row.** Stored M3U input channels have no virtual id,
  so all rows shared one identity: selection marked every row, the open edit panel did not reload when another
  channel was selected, and a save replaced every row. The explorer response now assigns each such channel a unique
  explorer-local id.

- **Shared HLS sessions continue on a healthy mirror after the active origin fails.** When the active origin
  failed during playback, the content check against the alternative mirror tried to pin the reference segment
  file a second time. A completed startup segment already holds that pin, so the check failed with
  `switch-resource-unavailable` and the session never switched, even though the mirror served matching media.
  The check now reuses the existing pin of the completed segment. Content comparison is unchanged.

- **Stalker aliases now play with their own MAC and session.** An alias with its own MAC received the main
  account's resolved URL, so playback ran on the main account's MAC instead of the allocated alias. Playback now
  uses the alias's own `create_link` result, and a 4xx refresh re-resolves with the allocated account. The link
  cache and resolve serialization are keyed per account. HLS playlist refreshes resolve a fresh link for the
  pinned account instead of rewriting the stored URL. When the portal rejects a cached link on a playlist refresh
  (4xx or a body that is no playlist), tuliprox requests one fresh `create_link` for the same account, retries once
  and binds the session to the new link. The retry sends the session cookie of the new link's host, not the old one.
  Timeouts, 5xx, 408, 429 and 407 do not trigger an extra portal call. A replayed alias URL stays bound to its alias
  when the account pin is cleared; another account resolves its own link.

- **CDN playback failover and recovery preserve provider bindings across all streams.** For inputs configuring
  `playback_provider`, standard HLS, catchup, and archive streams retain their provider profiles and query parameters,
  and alias accounts resolve their own upstream tokens instead of falling back to the root account. Established live
  sessions now switch to the next CDN mirror after an outage (404/5xx/timeout), while 401/403 never switch.

- **Removing a plugin no longer keeps the server down.** A `source.yml` that still named the plugin refused to start
  (``Can't start server: config source error: invalid plugin references: input x: no loaded plugin y provides
  fetch-input``), so uninstalling a plugin left an instance that could not boot. The start and a running server's hot
  reload now report every unsatisfied plugin reference once and continue; only the entries that name the missing
  plugin are inactive and keep their last playlist. A target whose processing filter calls `plugin.<id>.<fn>(…)` for a
  missing plugin now fails as a target (``target 'x' is inactive: its filter calls plugin 'y' …``) instead of silently
  dropping every item and reporting success. Saving `source.yml` through the API still rejects such a reference.

- **Web UI posters and logos no longer fail with providers that only serve players.** The image proxy behind the
  Web UI forwarded the browser's User-Agent to the provider; providers that block browsers answered 403, so most VOD
  and series posters stayed empty in the Playlist Explorer. The proxy now drops the browser's User-Agent and sends the
  headers of the input that hosts the image, or the configured `default_user_agent`.

- **API user records retain every optional field position.** Runtime writes preserve empty network, plan and filter fields
  in the complete V7 layout, so subsequent starts do not repeatedly migrate records with omitted trailing fields.

- **User database repair archives are excluded from startup migration.** Directories whose names start with
  `api_user_repair_backup_` and their contents remain untouched by the automatic database scanner, including when supplied
  as scan roots or marker locations. Legacy V1/V2 backups can remain beside the repaired database without blocking startup;
  archived V3 databases do not acquire new lock files.

- **Playlist Update: "All" selects, status badges use status dots.** Clicking "All" under "Affected targets" now
  always selects every target instead of toggling all of them off on a second click; single targets still switch on
  and off. Status badges (input result, cluster chips, update details) show a round status dot in front of the label,
  like the health badge, instead of mixed leading and trailing check marks. Cluster chips are neutral, target buttons
  use the theme's primary color when selected, and the scrollbar is narrower and tinted with the theme color.

- **Recording entries visible in the collapsed sidebar.** The collapsed sidebar referenced the icons `LibraryOutline`
  and `ScheduleOutline`, which do not exist, so the Recordings and Recording rules buttons were blank. Both sidebar
  modes now use `VideoLibrary` and `Calendar`.

- **Scheduled tasks keep their local time across DST switches.** The scheduler fixed the UTC offset when it started,
  so after a daylight saving switch a job planned for 08:00 ran at 07:00 (autumn) or 09:00 (spring) until the next
  restart. Each run is now calculated in the local time zone, including the switch. The time zone is the one of the
  process (`TZ` in Docker, default `UTC`).

- **Image/resource proxy fails fast on upstream errors and limits per-host concurrency.** The image/resource proxy
  no longer retries a failing upstream image three times (each failing image could block a browser slot for minutes),
  fails after 15 s waiting for the response (the limit applies to waiting for the response, not to the image transfer),
  and limits concurrent upstream fetches per host to 6 to avoid provider overload.

- **Xtream list order stays sorted after stream or series info resolves.** Resolving VOD or series info updates the
  target database in place, and every commit removed the sorted index, so later list requests returned items in
  virtual-id order. The Xtream target write path now keeps the index (new or moved keys are merged in) and reads values
  by primary key while the index is older than the database. Disk and memory cache list the same items in the same
  `(source_ordinal, virtual_id)` order.

- **Filters are no longer limited by the parser stack.** A filter that expanded to more than a few dozen terms was
  rejected with `stack limit reached` on the static-musl build and left the container restarting. The parser dependency
  no longer probes the stack on musl, and a filter is now stored flat and read, rendered, evaluated and dropped without
  recursion, so a long `AND`/`OR` chain no longer needs stack. Existing filters keep their result, a rendered filter
  keeps its grouping when it is written back to the configuration, and oversized filters are rejected with an error
  naming the limit. The web UI filter view renders long chains without recursion, and the runtime watchdog drains
  queued syslog records before it exits for a restart.

- **Mapper arity errors name the function the user wrote.** A mapper script with the wrong number of arguments reported
  the internal enum variant (`Function accepts only one argument TitleCase`) instead of the function name
  (`Function accepts only one argument title_case`).

- **VOD from providers that label ranged media `text/html` plays again in reverse proxy mode.** The
  "Provider returned HTML content" check rejected every non-adaptive success response with a `text/html`
  content type, so a valid `206` movie (for example Matroska) served with the wrong type fell back to the
  error video. Responses with status `206` or a `Content-Range` header are no longer rejected on content type.

- **Token-only M3U streams on a `provider://` profile no longer fail with 503 on the HLS media manifest.** The HLS
  origin rewrite required the selected account's username/password even when the URL carries only a token and needs
  no credential substitution. Credentials are now required only when a rewrite actually happens.

- **Jellyfin catalogs no longer collapse to one item on a repeated update.** Jellyfin items lost their stable id
  when the input cache was read back, so all of them shared one UUID and the duplicate filter kept a single item.
  Any update that reused the cached input (new mapping rule, added source) published a catalog of one entry. The
  stable id now survives the cache. Existing Jellyfin input caches are rebuilt by the next full update.

- **Plex and Emby items keep the same Xtream id whether the input comes fresh or from the cache.** The cache restored
  a different identity than the fresh download, so a series could receive a new Xtream id once an update reused the
  cached input. Both now use the stable media-server id. Items that were first published from a cached input get a
  new Xtream id once.

- **Plex, Jellyfin and Emby movies show their poster in Xtream clients.** `get_vod_streams` returned an empty
  `stream_icon` for media-server movies because the image reference was stored only in the stream properties. The
  poster is now exposed through the resource proxy like the series cover.

- **HLS segments free the provider slot when the upstream download ends.** A proxied HLS segment kept its provider
  slot until the client had read the last buffered byte, or until the socket idle deadline closed the stream. Players
  that request the next segment while the previous one is still being read (mpv, ffmpeg) were answered with the
  capacity-exhausted response and could not start with `max_connections: 1`. The slot is now released as soon as the
  provider finished the segment; the already buffered bytes are still delivered completely. Errors, timeouts,
  cancellation and non-HLS streams keep their previous release behavior.

- **HLS playlist refreshes no longer need a free provider connection.** A manifest (m3u8) refresh of a running HLS
  playback waited up to 5 seconds for a free slot on its pinned provider account and then failed with a 503 while a
  segment held the only connection (`max_connections: 1`), stalling the player. Playlist text is now fetched without
  allocating, waiting for or failing on provider capacity; only the media segments occupy a connection. A new
  playback still has to pass admission and account selection.

- **Input cards and target pipeline details in the playlist update view wrap side by side.** The input cards and the
  per-target entries under an input's update details are sized to their content and flow into a wrapping row instead of
  one tall column.

- **`mcp.allowed_origins` entries match the browser `Origin` header.** Entries for `http`, `https`, `ws` and `wss` are
  canonicalized when the configuration loads: the host is lowercased and a default port is dropped, so
  `https://claude.ai:443/` is stored as `https://claude.ai`. User info in an entry is rejected. Custom schemes are kept
  as written.

- **A keys-only B+tree scan reports an undecodable key of a deleted entry.** Like the entry scan, it now decodes the
  key before it skips a tombstone instead of silently hiding the corruption.

- **First HLS segment after a restart no longer times out on a large cache.** The first cache write scans the whole
  HLS cache directory to account its size, and that scan ran inside the per-attempt segment write deadline. With many
  cached files the scan alone exceeded the deadline, so the first attempt failed, was retried and could delay or fail
  the client's first segment. The scan now runs before the deadline starts, and concurrent writers share one scan
  instead of each walking the directory.

- **EPG database writes take the EPG file lock.** A playlist update wrote the target EPG database without the file
  lock that XMLTV, EPG inspection and the EPG grid hold while reading it, so a steady stream of EPG reads could delay
  the update indefinitely. The write now queues on that lock, which also holds back new readers until it is done. The
  Web UI EPG listing also no longer takes the lock twice, which could deadlock against a queued write.

- **Stream history search honours the selected fields again.** `GET /api/v1/stream-history` rejected the
  `search_field` query parameter that the Web UI sends (`search_field=title&search_field=group`) with `400`, because
  the query extractor cannot read repeated keys into a list. The endpoint now accepts one or several `search_field`
  values.

- **`--dbm` can dump input playlist databases again.** Input M3U databases (`m3u_<input>.db`, string keys) failed with
  `wrong msgpack marker FixStr(..)` because the viewer committed to the `u32` key type before decoding any key and never
  fell back to string keys. The first entry is now probed before output starts, and B+Tree decode failures are
  logged at debug level since callers report them.

- **Media-server stream pass-through is limited to media-server inputs.** During provider allocation, only
  `media-server://` stream references of Emby, Jellyfin and Plex inputs are accepted as-is. Native URLs now go through
  provider matching, and a `media-server://` reference on any other input type is rejected. Native URLs are matched
  against the media server base URL, since media servers authenticate with tokens or API keys and not with credentials
  in the stream URL.

- **`file://` URLs are no longer mangled in sanitized log output.** With sanitizing enabled, a local path such as
  `file:///home/user/data/epg.xml.gz` was logged as `file://***/home/user/data/epg.xml.gz`. Local file URLs carry no
  host or credentials, so they are now logged unchanged.

- **Playback of Emby, Jellyfin and Plex inputs no longer fails with an unavailable-channel clip.** The provider
  allocation compared the virtual `media-server://` stream reference with the provider host and rejected it as an
  unmapped provider URL, so the media-server stream was never opened. Media-server references are now accepted as-is
  for the allocated provider.

- **Long Telegram and ntfy notifications are no longer rejected.** Telegram accepts at most 4096 characters (UTF-16
  units) and ntfy 4096 bytes per message; neither channel had a limit, so a large watch or statistics notification
  failed and landed in the dead letter queue. Telegram now cuts the final text, after `MarkdownV2` escaping, and drops
  an escape that the cut separated from its character; ntfy bodies are truncated like Pushover's.

- **Short EPG and player guides stay empty when playlist and XMLTV ids differ only in case.** A live channel whose
  EPG id matches a guide channel case-insensitively (for example `usa4k.us` against `<channel id="USA4K.us">`) now
  adopts the guide's spelling, so the playlist `tvg-id` / `epg_channel_id`, the XMLTV `<channel id>` and the EPG db
  key are identical. Previously the exact `get_short_epg` lookup and case-sensitive players missed these channels
  unless `epg_output.lowercase_ids` was enabled. Affected ids change their visible case after the next target update.
  The new target option `epg_output.adopt_guide_id_case` (default `true`, also in the Web UI target options) keeps
  the playlist's original spelling when set to `false`.

- **Shared HLS retries an origin account reserved for another session.** A bound account that is briefly reserved
  by a competing session or an in-flight binding handoff is now retried within the existing acquire budget instead
  of failing the segment fetch immediately. Ownership checks and rebinding rules are unchanged; a permanently
  foreign reservation fails once that budget is spent.

- **Shared HLS recovers from missing segments at the head of a new live window.** HTTP 404/410 responses for the
  first segments of an unpublished live window advance the startup head instead of blocking the initial playlist.

- **Table pagination and settings errors.** Pagination clamps navigation and page ranges to valid bounds and rejects
  unsupported page sizes. Internal settings task failures return HTTP 500; oversized request bodies return HTTP 413,
  while other body read failures return HTTP 400. Account and token checks remain active after waiting for settings locks.

- **Proxied live HLS keeps its provider account when the client IP changes.** A player that refreshes its playlist
  from alternating client IPs (dual-stack IPv4/IPv6, WLAN/mobile switching behind a reverse proxy) created a new
  playback owner on every IP change. The new owner had no lease or provider affinity, went through normal lineup
  selection and could land on another provider account, so the provider saw one playback on two accounts. With the
  shared HLS cache off, an entry request whose provider returns a media playlist is now answered with a single-variant
  master playlist. Its variant URI is a sealed token that carries the session token, so every refresh keeps the original
  owner, lease and affinity. The playlist downloaded on the entry request is handed to the immediate variant request,
  so channel start does not fetch the same playlist twice. A refresh after the session has expired recreates the
  session from the token and runs the same access checks and admission as the entry route; a session that was
  evicted, kicked or terminated is not recreated.
- **HLS tokens carry an explicit resource kind.** Manifest and media references are classified from the playlist and
  the tag that references them instead of the `.m3u8` extension, so catch-up manifests behind `.ts` or extensionless
  URLs are admitted as playlist requests and rewritten as playlists, also with a `Range` header. Playlists that list
  other playlists under `#EXTINF` count as master playlists. Child manifests are only fetched from the provider account
  that resolved them (a stale one answers `404` without ending the playback), and a media URI resolved by another
  account answers `404` instead of being fetched with that account's credentials; manifest refreshes forward the provider
  session cookies stored for the playback, only to the host that set them, and catch-up refreshes renew the lease with
  `catchup_session_ttl_secs`. Provider session cookies now survive URL changes on the same host.
- **An upstream response that is not an HLS playlist is a failed manifest.** HTML or JSON bodies answered with `200`
  were rewritten and served as a playlist. On an entry request they now end the session and return the
  channel-unavailable manifest; on a playlist refresh they answer `502` and keep the session, so the player retries.

- **A continuing playback keeps its provider after its reconnect window ends.** When an HLS player paused requests
  longer than `hls_session_ttl_secs`, its lease expired and the next request ran priority selection again, so a playback
  that had fallen back to an alias moved back to the primary account and then back to the alias. A playback now returns
  to the provider that last delivered its media for `provider_affinity_ttl_secs` after the reconnect window. This
  preference holds no connection slot and never causes a grace over-allocation while another provider has a free slot:
  a full provider still falls back to the lineup. Provider errors on the preferred provider, preemption, kicks and
  timeouts end it immediately; a failure on a fallback provider keeps it. It applies to reconnect-capable playback
  (HLS, DASH, Catchup, VOD), not to one-shot live MPEG-TS responses. A delayed failure of an older binding cannot end the preference of its
  successor. Terminating an HLS session or kicking its client now also releases the provider lease and preference of
  the binding that session acquired, which the per-retry public HLS token previously left in place. Terminating an
  unknown or outdated session token leaves a newer playback of the same client, user and channel untouched.

- **Banned, disabled or expired provider accounts are excluded from allocation and remembered.** A login or expiry
  response that reports `Banned`, `Disabled` or `Expired` excludes the account immediately and stores the exclusion in
  `source.yml` (`account_disabled: true` for a root account) or the alias CSV (`enabled` = `0`). `Pending` and other
  non-terminal states only exclude the account at runtime until the provider reports it as usable again. A stream
  rejected with HTTP 401/403 sends no request of its own; it only asks the Xtream expiry worker to check the account,
  which still queries each account at most once per 24 hours and each panel at most every 5 minutes. A stored
  exclusion is cleared by a panel renewal or credential update of that account (this also re-enables an alias that was
  disabled by hand), or by resetting the flag in the file. An expired root
  account no longer disables the whole input; playlist updates use the first usable alias instead. Configuration
  backups are now named `<file>-<path hash>-<timestamp>-<random>`, and the latest ten are kept per source file. Backups
  written in the previous format (`<file>_<timestamp>…`) are not pruned automatically; delete them manually if they are
  no longer needed.

- **Stalker playback resolution now says why it failed, retries a rejected session, and can fall back to the stored
  command.** A playback request that could not be resolved reported a single message naming the requested item's portal
  id, while the actual cause — no published catalog for the configured portal identity, an item missing from the active
  generation, an item without a playback descriptor, or a `create_link` refusal — was written to the debug log or
  nowhere at all, which made a portal refusal look like a mismatched stream id. Each of these stages now logs at warning
  level with the input name, stream id, item name and the portal's sanitized error, and the resolution reports the
  portal's reason once its candidates are exhausted. A portal that rejects the session (HTTP 204/401/403/456, or a
  Ministra `code` of 44 / 440..=449 inside a `200 OK`) no longer ends as "could not be resolved": the cached session is
  dropped, a fresh handshake is issued and the request is retried once, which is the recovery the typed token-rejection
  error was introduced for but nothing called. Items whose persisted playback descriptor is empty now resolve through
  their stored `cmd`, so a row that still carries the portal command stays playable.
- **A playback request no longer discards the published Stalker catalog.** The active-manifest lookup used by playback
  resolution and by the disk playlist sources replaced the published manifest with an empty one and deleted the refresh
  checkpoint whenever the stored identity did not match the configured one — for example after editing the input's
  Stalker block or changing the MAG preset. The catalog files survived but nothing could resolve, and the running
  refresh lost its resume point. Read paths now report "no published catalog for this identity" and leave the
  publication state to the refresh that owns it.
- **Resource URLs no longer expose internal destinations.** Resource URLs are classified before they are written into
  playlist or EPG output: only a provably public destination is handed to the client, everything else (`tvg-logo`,
  `tvg-logo-small`, Xtream covers and backdrops, EPG channel and programme icons, Web UI item icons) is replaced by an
  authenticated resource link. This also covers redirect mode (`resource_rewrite_disabled: true`), where a
  network-internal image is proxied instead of being published, and an image without a client-visible base URL is dropped
  rather than written through. Destinations local to the Tuliprox host — loopback, link-local, cloud metadata — are
  dropped from the output and refused by the resource route, and an upstream failure is reported as a generic
  `502 Bad Gateway` instead of relaying the destination's error response. The refusal also happens while the connection
  is built, so a destination cannot resolve to a public address during the check and to a local one afterwards. A name
  whose lookup produced no answer stays non-public for ten seconds rather than for minutes, so a resolver hiccup does
  not pin a destination to the proxy for the rest of its verdict lifetime.
- **Resource proxying keeps respecting the configured proxy.** Every redirect hop of a resource URL is classified on
  its own: a hop that is not provably public connects directly, so a self-hosted media server on the local network stays
  reachable, while every other hop - including the public destinations of the Web UI resource route and a public hop
  reached through a redirect - goes through the configured `proxy` block. Resource requests therefore cannot disclose
  the operator's address to a resource host. A redirect to a destination local to the Tuliprox host is refused without
  being requested, and both resource clients refuse such an address again while the connection is built, so a name that
  was classified as public cannot resolve to a local address afterwards. The configured proxy hosts are exempt from
  that guard, so a proxy on the loopback interface (`proxy: http://localhost:8118`) keeps working instead of making
  every public resource fetch fail. A resource name that does not resolve locally is fetched through the configured
  proxy, which can still resolve it (for example with remote DNS); a destination that resolves to a private address
  keeps connecting directly. Redirects are followed one hop at a time, bounded to five hops.

- **Duplicate input and alias names fail the configuration load again.** Input names and alias names share one
  namespace, and a duplicate silently resolved to whichever member was inserted last, so a request could run against
  another input's playlist, credentials, and limits. The check that rejects such a configuration is part of the sources
  load again, which also means an invalid reload is reported instead of replacing the running configuration.

- **Streaming and connection management: resolved silent async hang / deadlock during client kicks and concurrent stream load.**
  Under concurrent stream traffic, `tuliprox` would occasionally stop logging and serving requests (the Web UI became
  unreachable and active streams dropped) while the container remained in a running state with near-zero CPU and memory
  usage. Thread inspection revealed Tokio worker threads parked in `futex_wait` or `epoll_wait` with no crash or panic.

  Several interrelated issues contributed to this stall:
  - Hyper's HTTP/1.1 `graceful_shutdown()` only prevents accepting subsequent requests on keep-alive connections; it does
    not abort active streaming response bodies. When a client was kicked while streaming live media, the server's serve
    loop waited indefinitely on `conn.as_mut().await` as long as the client continued reading bytes, postponing the
    associated upstream provider release and holding provider slots indefinitely. Forced socket closures now actively
    drop the connection transport (`drop(conn)`), terminating in-flight response bodies and triggering immediate provider
    cleanup.
  - Connection close signals were delivered via unaddressed broadcasts, meaning an unrelated receiver could report
    delivery success even if no transport task listened for the target socket address, causing the fallback provider
    cleanup on kicks to be skipped. A per-socket `SocketCloseState` (`Open` / `Closing`) using oneshot channels now
    ensures targeted signal delivery, preserves provider allocations across duplicate kicks until transport termination,
    and reliably invokes fallback provider cleanup when unreceived.
  - In `ActiveUserManager`, empty user records were removed by dropping and re-acquiring the write lock on the connections
    registry, causing severe lock thrashing and starvation against concurrent periodic tasks (such as active user logging).
    Empty user records are now removed atomically under the same lock acquisition.
  - In `SharedStreamManager`, the shared registry lock guard is now explicitly dropped prior to secondary asynchronous
    cleanup and meter token cancellation.

- **Provider priority was ignored and a second concurrent client failed with a source error while capacity was free.**
  Provider-slot reservations were granted as soon as a playback opened a provider, so an HLS/DASH entry that only ever
  served a manifest — or a player that retried its manifest and gave up — still held a reservation for the whole
  `hls_session_ttl_secs` window. Because HLS entry session tokens carry a per-attempt suffix, every retry created a
  *separate* reservation under a *separate* owner. Those reservations were foreign to one another and to unrelated
  clients, so a higher-priority provider was skipped as reserved even after the active connection counters had reached
  zero and playback fell through to a lower-priority alias. Clients sharing one reverse-proxy socket hit this
  constantly, which looked like exhausted capacity or socket-based reservation collisions.

  Reservations are now provider slot leases with an explicit confirmation step. A lease starts unconfirmed, pins the
  provider for its own playback, and blocks nobody else. Only real media delivery confirms it — the first provider media
  byte forwarded to a client as an `OK`/`206` media response. Manifest, HEAD, key, map and error fetches never confirm a
  lease — and only a confirmed lease with a configured reconnect
  window reserves capacity against other playbacks. Unconfirmed leases expire after a short startup deadline regardless
  of TTL, so abandoned starts and manifest-retry loops no longer accumulate. One owner holds at most one lease, so
  repeated requests of the same playback reuse their slot instead of stacking a reservation per attempt.

  Lease end is outcome-driven: a clean finish of a reconnect-capable playback (HLS, DASH, VOD, series, catchup) keeps the
  slot as an idle lease for its window, while provider failure, preemption, kick and timeout release capacity
  immediately. The `Skipping reserved provider ... for <SocketAddr>` message is replaced by a structured decision log
  carrying the reason, current and maximum connections, foreign reserved slots, and the active/starting/idle slot split,
  so a fallback decision can be audited without inferring it from a socket address.

  Playback cleanup is now request-specific. Parallel segment, range and reconnect requests carry independent request
  identities, while a provider-binding generation prevents delayed cleanup from releasing a newer successor binding.
  Provider allocations are owned by drop guards until they are explicitly transferred, closing cancellation gaps during
  provider open, grace handling and HLS origin refresh.

  Shared MPEG-TS subscribers now have identities independent of their transport socket, so clients sharing one reverse
  proxy connection cannot replace or cancel one another. Subscriber queues enforce byte and chunk budgets, slow clients
  have progress deadlines, and incomplete burst replay ends only the affected subscriber instead of skipping into live
  delivery. Cleanup admission is bounded by the new `reverse_proxy.stream.cleanup_queue_capacity` setting (default
  `4096`); mandatory HLS cleanup uses a reserved control lane. Graceful shutdown closes admission, releases active
  claims and provider leases, and waits for owned streaming and cleanup workers to finish.

- **PTT title parsing: fixed panics on multi-byte UTF-8 character boundaries (e.g. en-dash `–`).** During title
  metadata parsing (such as background VOD/series metadata enrichment), previous match indices recorded from earlier
  handlers (e.g. `year`) could become stale after preceding handlers removed matched substrings in-place with
  `replace_range`. In the `volumes` handlers, slicing `&title[start_index..]` using the stale index caused a worker
  thread panic (`start byte index X is not a char boundary; it is inside '...'`) whenever the offset landed within a
  multi-byte UTF-8 sequence such as an en dash (`–`), em dash (`—`), or non-ASCII characters, crashing the background
  update worker. Slicing offsets in `volumes` now clamp and snap down to the nearest valid UTF-8 character boundary
  (`is_char_boundary`), and `parser.rs` string operations (`replace_range` and title truncation) now explicitly verify
  char boundaries before slicing.

- **Playlist update status reads no longer block an async request worker on filesystem I/O.** The existing input
  status reader runs on the blocking pool; its status format and reload projection are unchanged.
- **Xtream disk processing preserves successful cluster downloads when another cluster request fails.** Existing
  per-cluster quality checks still apply, while the failed cluster retains its previous data.
- **Stalker acquisition failures now identify the affected requested clusters.** Portal, client, storage and handshake
  errors mark only requested, non-skipped clusters as failed instead of leaving their status unknown.
- **The Library catalog status initializes storage before its first read.** A fresh installation reports zero catalog
  counts, while initialization failures and corrupt catalog data remain errors rather than appearing empty.

- **Trakt curation now requires an explicitly configured Client ID.** Tuliprox no longer bundles or falls back to a
  shared Client ID. Blank or header-invalid `trakt.api.api_key` values now produce one target-scoped warning and skip
  only optional Trakt curation without making an HTTP request; other target processing continues. Trakt `401`, `403`,
  `404`, and `429` responses now have actionable, resource-aware messages, while independently successful lists and
  charts remain available.

- **Empty playlist updates no longer replace previously published input or target data.** A completely empty refresh is
  treated as a failed update and keeps the last usable playlist and its virtual-ID mapping intact. This prevents
  transient provider/download failures from making channels disappear or assigning different IDs when service
  recovers. An intentionally empty target must therefore be disabled or filtered operationally instead of being
  published as an empty refresh.

- **M3U alias failover now uses the allocated provider's opaque query credentials.** When capacity allocation moved a
  stream from the primary input to an alias, a playlist URL carrying credentials such as `token` or `api_key` could
  retain the primary provider's value because failover only understood base URLs and username/password credentials.
  Tuliprox now matches authentication-like query fields against the configured M3U account URL and replaces both key
  and value with those of the selected provider while preserving unrelated query parameters. Different key names such
  as `token` and `api_key` are mapped only for an unambiguous one-to-one pair; ambiguous mappings fail closed.
- **Admission: a request that ended up denied anyway could leave several other streams killed behind it.** Eviction is
  destructive and is never rolled back, but the strategy loop would kick a target, find the retry still denied, and
  move straight on to the next eviction strategy. The loop now samples `user_connections` either side of the kick. A
  kick that reduces the count is real progress and later strategies still run, which keeps the over-limit case — a
  hot-swapped config that lowered `max_connections` — converging; a kick that frees nothing skips further `Evict`
  decisions for the rest of the walk. `Grace` strategies are still evaluated either way.
- **Admission: a request that lost the queue race walked the eviction strategies on a stale count.** The resolver read
  the admission state, then queued on the per-user gate, then used the snapshot it had taken *before* it queued — so it
  could evict a live connection to free a slot the winner had already released. The state is re-read after the gate
  (and after the empty-strategy check, so the uncontended path costs nothing extra) and the grace context captures the
  fresh kind. This does not close the wider check-then-register window: the slot is registered by the caller outside
  this gate, so two requests at `max_connections - 1` can still both be admitted.
- **Admission: a suppressed eviction misaligned the strategy index and replayed a grace strategy.** The loop counted
  with a manual index incremented at the end of the body, and the eviction-reentry suppression arm exits via `continue`
  and so skipped it, handing every later strategy an index one too low. That index is what
  `GraceResolutionContext.strategy_index` stores, and the post-grace fallback resumes at `strategy_index + 1`: with
  `[EvictUserOldest, GraceHoldStream]` and the eviction suppressed, the grace recorded index 0, so the fallback slice
  restarted at the grace strategy itself and replayed it instead of moving past it. Now counted with
  `iter().enumerate()`, so the index cannot drift from the item.
- **Events: watch payloads carried synthesized prose where a plugin expected channel titles.** The watch handler
  truncated its own lists by pushing a sentence into them — "... 42 more added entries omitted" beside real channel
  titles, or "5000 entries added. Detailed list suppressed" replacing the list outright. That was legible to the text
  template and to nothing else: the payload is serialized straight to JSON for plugins, and a plugin has no way to tell
  a sentinel from a channel actually named that. The subject line had the same problem from the other side — it read
  `added.len()`, so a suppressed change of five thousand announced itself as "1 channel(s) added". `WatchChanges` now
  carries `added_total`, `removed_total` and `truncated`; the lists stay pure channel titles, the counts stay true
  whatever the lists carry, and the plain-text renderer spells the omission out itself. `WatchChanges::new` sets the
  totals from the lists, so a caller that is not truncating cannot get them out of step.
- **Events: a failed local library scan reported itself as finished.** The failure path emitted the same progress
  variant with `status: Error`, and the taxonomy mapped that variant to the completion id unconditionally, so a failure
  reached operators as "A local library scan finished" at info severity. The id is now discriminated on the status the
  payload already carries — the way playlist updates have always discriminated on their state — and severity comes from
  the registry with no second table. The emitter was already reporting the status correctly; nothing downstream was
  reading it. See Breaking Changes for the subscription consequence.

- **Messaging: an edited bot token, webhook URL or template did not take effect until a restart.** The channel set and
  the compiled templates are cached so a notification does not rebuild every channel — and a fresh HTTP client with
  them — on every send, but nothing invalidated those caches on config reload. They are now invalidated when the config
  reloads.
- **Messaging: a successful playlist refresh with statistics notified twice.** The run summary went straight to the
  notification layer as a second message while the bus carried the bare outcome, and both resolved to
  `playlist.update.completed` — so one refresh produced two notifications, neither carrying the other's content, and a
  bus subscriber saw an outcome with no detail. The outcome, per-source statistics and aggregated error text are now one
  event emitted once at the end of the run. The WebSocket frame is unchanged, so the Web UI sees what it always did.
- **Messaging: disk alerts were gated on somebody being subscribed by mail.** The emission itself checked the
  subscription, so a plugin or any other consumer watching for disk pressure saw nothing unless an operator happened to
  want the same event on the same channel. The notification layer already drops unsubscribed events, so the check is
  gone.
- **Auth: changing a password invalidated nothing.** `pwd_version` was minted into every web token and checked in
  exactly one place — the refresh endpoint — so a token issued against the old password kept working on every guarded
  route until it expired. Together with `token_ttl_mins: 0` meaning ~100 years, a leaked token was effectively a
  permanent credential. The check now runs on every request whose principal is a web user, and rejects `pwd_version: 0`
  rather than treating it as "skip", which is how the refresh endpoint's own copy could be bypassed. Users will be
  signed out after a password change, which is the intent.
- **Auth: revoking a permission had no effect until the token expired.** The permission check read the snapshot minted
  into the token. The effective set is now the intersection of the claim with what the live config grants, so a
  revocation takes effect on the next request. A new *grant* still requires a refresh, because a token must never end up
  with more authority than it was issued with. Three permission paths that had drifted apart — one with no schema gate,
  no subject gate and no password-version check at all — now share one implementation.
- **Auth: the configured JWT issuer was never validated.** Token validation checked expiry and nothing else, so `iss`
  was decoration. It is now checked, including on the WebSocket paths, which previously carried a bare secret across
  task boundaries and so had no issuer to check against.
- **Auth: an access token minted for one purpose was valid everywhere.** Internal access tokens signed only a timestamp
  and a TTL, so any valid token verified at every place a token was accepted. The capability scope is now mixed into the
  keyed hash and is a compile-time constant on both sides, never caller-supplied. The token string format is unchanged.
- **Auth: a user's subject id is derived from the configured username.** The id in tokens, recordings, rules,
  per-user quotas and token revocations is `web:<username>` for web users and `api:<username>` for proxy API users,
  taken from the configured name rather than as typed at sign-in. The identity registry
  (`identity_registry.json`) that mapped usernames to random ids is removed: nothing called its rename, so it only
  added a file that had to survive every restart. An existing `identity_registry.json` is ignored and can be deleted.
  Renaming a user in the configuration starts a new principal.
- **Auth: passwords typed at the terminal were left in memory.** The interactive password generator left two plaintext
  `String`s sitting after it returned; they are now wiped, the same discipline already applied to a password arriving
  over HTTP. A dead duplicate of the credential type that was never declared in its crate root has been removed.
- **Notifications: a typo'd webhook burned every retry attempt.** Delivery outcomes could not distinguish "retry me"
  from "this URL is malformed and will fail identically forever", so a permanent failure ran the full exponential
  backoff before dead-lettering, and a `429` was retried straight back into the rate limit it had just hit.
- **Notifications: a newly added event kind was silently undiscoverable.** Template discovery iterated a hardcoded
  variant list rather than the event registry, so a new kind's templates were never found — a failure with no error
  message. It now iterates the registry, and still finds legacy template filenames.
- **Events: several event kinds reached no WebSocket subscriber at all.** The wire mapping was a hundred-line match
  nested three deep inside the socket loop, where a kind reaching no arm looked exactly like a kind deliberately
  ignored — and the test meant to catch that had been failing since the disk-alert event joined the bus. The mapping is
  now a pure function with tests that iterate every event kind, so a variant added later fails the tests instead of
  silently reaching nobody.
- **Events: a stream ending at shutdown lost its last window of transferred bytes.** The meter sampler was cancelled in
  `Drop`, which cannot await. The registry is now flushed explicitly at shutdown, after the connection manager, so the
  final batch reports what the streams actually transferred.
- **Events: the bus dropped events under load with nothing to show for it.** Capacity was hardcoded at 10 for
  everything, which a playlist refresh routinely outruns — the evidence was already in the tree, in a dedicated lag arm
  in the notification bridge and an entire resync recovery path in the WebSocket. Capacity is now configurable and
  defaults to 256, and drops are counted and reported at `GET /api/v1/events/stats`.
- **Config: mapper and counter field names were rejected for their casing.** The allow-list was compared
  case-sensitively while the field accessor compared case-insensitively, so a mapper naming `NAME` was rejected at
  config load even though writing it would have worked. Both now resolve through the same typed parse. Every previously
  valid config stays valid; some previously rejected ones are now accepted and behave correctly.
- **Config: a config report listed only the first bad rule.** Sort rules and target renames aggregate every child's
  error again, so a config with three bad rules reports all three in one pass rather than one round-trip at a time.
- **Stalker: a `403` was retryable or not depending on which layer noticed it.** The same refusal arrived as either a
  token rejection or a bad status, and callers were matching on variants to answer questions the variants were never
  organised around. Errors now carry a classification, and auth failures are deliberately not retryable so nothing loops
  on a rejected token. Provider redaction is also unified: the three unrelated answers to "what must never reach a log
  line" (error URLs, the debug-dump writer's inline key list, and the Xtream sanitizer) are now one module with one
  key list, and the JSON redaction walk catches nested keys, which the debug-dump writer's own copy never did.
- **Web UI: disk-space alerts could not be enabled from Config → Messaging.** The messaging form only included the
  `messaging.disk_alert` block when a threshold field was touched, and the save-time cleanup dropped the block whenever
  all thresholds still equalled their defaults — even though the block's presence is what enables the alerts. The
  `DiskAlert` entry in `notify_on` is now the on/off switch: checking it writes the block (default thresholds when
  untouched), unchecking removes it, and default-valued blocks are no longer stripped on save.
- **DVR: cancelling a recording could kill a different one.** `cancel_recording` read the active slot, compared the
  uuid, then called the no-uuid `cancel_active()`. If ffmpeg finished in between and the queue promoted another
  recording, that innocent recording was cancelled instead. Now cancels by uuid.
- **DVR: a disk-pressure sweep deleted the entire recording library.** The stop condition compared a free-space
  measurement taken once per pass against the low watermark, ignoring the bytes the pass had already reclaimed, so it
  was constant for the whole pass — false on the first candidate and false forever. A single trigger therefore deleted
  every completed recording instead of just enough of them. The projected free space now folds in what has been
  reclaimed.
- **DVR: the recording module did not build on Windows.** `utils::recording_paths` carried a blanket `#![cfg(unix)]`,
  which erased the module and left every caller with unresolved imports. The gate is now scoped to the single
  `O_NOFOLLOW` line it was needed for; the no-clobber and no-follow guarantees are carried by `create_new` and
  `symlink_metadata`, which behave identically on all supported targets.
- **DVR: `recording.enabled: false` was only half-honoured.** The REST routes refused requests while the rule
  scheduler kept materializing tasks and the WebSocket kept streaming recording data. All four gates — routes,
  scheduler, supervisors, socket — now share one predicate.
- **DVR: WebSocket delta filtering dropped tasks under load.** The visible-id set was built with `try_lock`/`try_read`
  on all four queue guards and silently skipped whichever was contended, so recordings vanished from the client until
  the next full snapshot. It now waits for the same committed boundary the snapshot path uses.
- **DVR: filenames were barely sanitized.** Only `/` and `\` were replaced, letting control characters,
  Windows-reserved characters, trailing dots/spaces, and BiDi override codepoints reach the path the muxer opens.
  Programme titles now pass through a single sanitizer that guarantees one safe path component.
- **DVR: duplicate detection was bypassable.** The key was `(url, start_at, duration_secs)` OR `file_path`. The
  `file_path` half was dead (paths are disambiguated with a `_N` suffix, so they never match) and `start_at` is
  `now.max(scheduled_start)`, so every request for a currently-airing programme produced a different key and could be
  booked repeatedly. Identity is now derived from the rule occurrence, or the programme and source per quota pool.
- **DVR: a failed rule delete could lose upcoming recordings.** `DELETE /rules/{id}?future=cancel` cancelled the
  occurrences first; if the rule store then failed, the rule stayed and its recordings were gone. The cancelled
  occurrences are now restored from a pre-cancel snapshot.
- **DVR: `recording_mut_at` could edit the wrong task.** The `Finished` arm returned element 0 rather than the located
  index. Currently unreachable, but a latent trap for any future caller.
- **DVR: a fatal ffmpeg error could loop until the window closed.** Retryability was decided by substring-matching the
  whole stderr line, which includes the source URL, so a provider path containing e.g. `connection-refused` made every
  failure look transient. URL-shaped tokens are now stripped before classification.
- **DVR: deletion authorization and the state transition could disagree.** The task was looked up, authorized,
  stamped, then looked up a second time, and the second lookup could see a different task. Authorization now runs
  inside the same mutation boundary that stamps it.
- **DVR: the `owner=` task filter accepted arbitrary values for non-administrators.** It returned an empty list rather
  than refusing, which read as if cross-owner queries were supported. Now `403` unless the caller is an administrator.
- **DVR: an ineligible edit reported a misleading reason.** Clearing rule provenance surfaced as
  `recording_invalid_state`; it now has its own `recording_provenance_immutable` code.
- **DVR: task status was rendered as Rust debug output.** The recording library showed `format!("{:?}", status)`,
  untranslated and inconsistent with the downloads view. Both now share one localized status pill, and every recording
  error code has a translated message in all shipped locales.
- **DVR: the socket could not report an actionable refusal.** A token predating a permission-schema bump produced an
  empty task list, indistinguishable from "you have no recordings", while REST correctly answered
  `recording_token_refresh_required`. A new `RecordingWsError { code }` frame carries the reason.
- **DVR: `NewEpisode` rules never matched anything.** The scheduler passes an empty EPG horizon to the planner, which
  matches those rules by walking programmes, so only `WeeklyTimeslot` rules could materialize. The horizon is still
  not wired, but the condition is now logged once per process instead of looking like a scheduler that found nothing.

- **Mapper Regex Capture Results**:
  - Regex expressions now evaluate one complete match instead of flattening later matches into duplicate,
    unreachable capture keys.
  - Every capture group from that match remains accessible by index (`.1` through `.n`), and named groups remain
    accessible by both index and name. A single unnamed capture also supports `.1` without losing scalar use.

- **Media servers no longer show a duplicate movie for every extra provider listing (STRM `flat` mode)**: under
  `flat: true` the movie folder is deduplicated by TMDB id, but each file was still named after *its own*
  provider title. Providers routinely list the same film twice with the tag written differently
  (`X [MULTI-SUB] - 2021` vs `X - 2021 [Multi Sub]`), so the second listing landed in the first one's folder
  under a name that does not start with the folder name — exactly what Jellyfin/Emby require in order to group
  alternate versions. Jellyfin's `VideoListResolver` then abandons version grouping for the *whole* folder and
  shows one movie per file. Every listing that reuses a folder is now named after that folder, so the existing
  `add_quality_to_filename` suffix (or the `[Version id#N]` collision suffix) distinguishes them and the media
  server shows a single movie with selectable versions. Applies to the `jellyfin`, `emby` and `kodi` styles.
  **Note:** this renames existing files in `flat` STRM trees; with `cleanup: true` the old names are removed on
  the next update.

- **The provider category is no longer appended to STRM movie file names in `flat` mode**: it was added as a
  collision guard, but the only files that can now collide are versions of the same movie (same TMDB folder,
  same quality string), which the existing `[Version id#N]` pass already separates. Jellyfin and Emby render
  whatever follows the folder name as the *version label*, so the category leaked into the version picker; the
  label now reads as the quality alone. Items with no TMDB id still carry the category — it is what keeps their
  folder unique — and for the `jellyfin` and `emby` styles they now carry it in the file name too, so the name
  still starts with the folder name (it previously did not, which quietly broke version detection for those
  items). `kodi` is unchanged here: it has no filename-starts-with-folder-name convention.

- **Two STRM versions of the same movie could silently overwrite each other when the name was very long**: the
  `[Version id#N]` suffix that tells colliding versions apart was appended last, and the writer then truncates
  the file stem to 250 characters — so for a long title the only distinguishing part was cut off and both
  versions resolved to the same path. The shared base is now trimmed instead, so the version label always
  survives.

- **Quality tags no longer demote widescreen films a resolution tier**: `MediaQuality` classified the
  resolution from the frame *height* alone. A letterboxed 2.40:1 film mastered at 1080p is 1920x796, so it was
  tagged `720p HD`; a 2.40:1 UHD master (3840x1600) was tagged `1440p QHD`. Resolution is now taken from the
  higher of the width-derived and height-derived tier, so scope films land in the tier they were mastered at.
  Height alone still decides when the width is unknown. Affects `add_quality_to_filename` STRM names.

- **STRM files are no longer rewritten on every playlist update**: authenticated tokens (STRM
  `/provider/resolve/…` URLs and M3U catchup URLs) used a random IV, so re-encoding the same item produced a
  different token every run. That made every STRM file's content differ on each update, so the existing
  `has_strm_file_same_hash` skip in `strm_repository` never matched and the whole STRM tree was rewritten every
  time (measured: ~28k files rewritten by a no-op update). The IV is now derived synthetically (SIV) from the
  secret, domain and payload, so the same item always encodes to the same token and unchanged STRM files are left
  alone. The token wire format is unchanged and the IV is still read from the token on decode, so **tokens issued
  by older versions keep working** — no STRM regeneration required.

- **Playlist Cache Load Failures No Longer Silent**: Xtream and M3U storage loads that fail due to corruption,
  version mismatch, or task panics now log an error before falling back to an empty playlist, instead of silently
  serving empty data. A genuinely missing storage file (first run) is logged at debug only, so normal startup stays
  quiet.
- **EPG Output Selection In Mixed Targets**: Fixed ambiguous EPG file selection when a target exposes both Xtream and M3U outputs.
  - Web UI playlist EPG and stream EPG APIs now explicitly prefer M3U EPG data and fall back to Xtream when M3U EPG is unavailable.
  - Xtream short-EPG now explicitly resolves Xtream EPG data.
- **Playlist Series Info For Input/Custom Xtream**: Completed `series_info` handling for input-based and custom Xtream playlist requests.
  - Input and custom Xtream requests now resolve series details via provider `series_id` instead of returning empty (`204`) responses.
  - Target-based `series_info` behavior is unchanged.
- **Async Local File Serving**: The local-file stream handler now canonicalizes paths with `tokio::fs::canonicalize`
  instead of the blocking `std` call, so the async runtime is no longer blocked while resolving the file path.
- **Template Expansion Efficiency**: Optimized `template.yml` / `template.d` multi-template expansion so sequence-style templates no longer
  duplicate unrelated entries during dependency resolution.
  - Sequence templates still resolve correctly and preserve order.
  - Missing-template and cyclic-dependency validation remains unchanged.
  - This reduces config/Web UI load cost for larger nested template collections.
- **Shutdown Diagnostics**: Stream-history shutdown now reports dead worker situations instead of silently swallowing them.
- **Release Workflow Safety**:
  - `master` releases now refuse to build non-release versions when the patch component is not `0`.
  - The release-version validation now runs before expensive build steps for an early exit.
- **provider:// Scheme**: Fixed `provider://` URL scheme resolution for failover scenarios.
- **Log Level Change**: Fixed runtime log level changes not taking effect.
- **API User Category Selection**: Fixed API user category selection in the Web UI.
- **Refactored Playlist And EPG Explorer**: Playlist Explorer and EPG Explorer have been refactored for improved reliability and UX.
- HLS session info now reports accurate duration and total transferred data.
- Removed open-ssl dependency
- **Infinite Fallback Video Behind Reverse Proxy**: The 6 fallback custom videos (`channel_unavailable`,
  `user_connections_exhausted`, `provider_connections_exhausted`, `low_priority_preempted`,
  `user_account_expired`, `panel_api_provisioning`) used to be served with an HTTP 200 OK header even when they
  represented a stream failure. A reverse proxy with `proxy_intercept_errors on;` therefore could not sever the
  socket, and the connection would hang open for hours ("ghost connections" / socket exhaustion under scraper
  load).
  - The new top-level `custom_stream_response_enabled: false` switch turns the 6 fallback factories into no-op
    responses so the call sites return a real HTTP error code (default `502 Bad Gateway`,
    `custom_stream_response_error_status: <4xx|5xx>`) instead of the infinite MPEG-TS loop.
  - The default `true` is unchanged behaviour: the configured fallback video is still served.
  - All 6 factories are routed through a single helper (`create_video_stream`) so the new behavior is centralized
    and applies uniformly without per-call-site changes.
- **Readiness counted disabled providers as free capacity.** `/ready` and the health banner included disabled
  inputs and aliases in the capacity calculation — for example accounts that expired and were switched off during
  config preparation. A fully used setup could therefore still report spare slots through members that cannot
  accept connections. Readiness now only considers enabled inputs and aliases, matching the provider lineups that
  actually accept connections.
- **`/ready` could report phantom readiness with unusable capacity.** When no enabled input was left, the
  endpoint answered `initializing` or even `ready` instead of `503 exhausted`; an empty enabled-provider slot
  list is now always treated as exhausted. The group capacity accumulator was also widened from `u16` to `usize`,
  so groups whose members sum beyond 65 535 connections can no longer overflow into a wrong state.
- **Health banner marked groups saturated although a fallback was idle.** The banner derived its saturation
  slots only from providers with active connections, so an enabled alias without connections was invisible and
  its spare capacity ignored. Slots are now derived from the configured enabled members (missing live counts
  default to zero), matching the `/ready` endpoint.
- **Xtream: a VOD document could carry a blank `container_extension`, and players appended `.null` to the playback
  URL.** The field is filled from the provider's `get_vod_streams` response, where a missing or null value collapses
  to an empty string, and only a per-item `get_vod_info` fetch or an ffprobe run fills it in afterwards. A provider
  that omits it therefore left every VOD document carrying `""`, and a client building
  `<stream_id>.<container_extension>` has nothing to append — several render the blank as the literal string `null`
  and go on to request `813563.null`. `get_vod_info` already fell back to the extension carried by the item URL; the
  four document builders that did not — the stream-list document, both no-properties paths, and the resolved info
  document, which delegates to a `StreamProperties` method with no URL to consult — now share that fallback. A
  non-empty provider value still wins, and an item whose URL carries no extension either still reports the blank.
  `create_vod_info_from_item` had the fallback but kept the leading dot that `extract_extension_from_url` returns, so
  a URL-derived extension was published as `.mkv` and would have built `813563..mkv`; it is stripped now. Series
  episodes are unchanged: their properties carry no provider URL at that layer.

## ⚙️ New Settings 3.4.0

- **config.yml (`jobs`)**: one block per lane - `playlist_update`, `library_scan`, `geoip_update`,
  `imdb_ratings_update`, `plugin_task` - each with `queue_size` (default 16, 1-1024), `history_size` (default 30,
  0-1000), `max_parallel` (default 1, `plugin_task` 4, 1-16; for `playlist_update` only with `process_parallel: true`),
  `pending_ttl_secs` (default 0 = never expire),
  `per_source_limit` (default 0 = no limit), `per_plugin_limit` (default 4, 0 = no plugin-specific limit) and
  `persist_pending` (default `false`). Changes apply without a
  restart. Editable in the Web UI under **Config → Jobs**. See
  [Background Job Queue](docs/src/configuration/jobs.md).
- **Plugin manifest `capabilities.system_jobs`**: lets a plugin queue library scans and GeoIP and IMDb downloads
  through `host-v1-3::enqueue-job`. Shown to the admin at approval.

- **config.yml / source.yml (`failover_groups.mode`)**: `automatic` (default) or `manual`; the target option overrides
  the global value.
- **failover files**: manual groups accept `shared: true`; `members` and auto override `order` accept member selectors
  (`name`, `title`, `name_regex`, `group`, `epg_channel_id`).

- **config.yml (`failover_groups`)**:
  - Added the global failover group settings: `match_by`, `match_as_ascii`, `match_normalize`, `epg_conflict`,
    `name_strip_quality`, `policy`, `allow_provider_grace`, `start` (`timeout_secs`, `max_attempts`), `failover`
    (`enabled`, `no_data_timeout_secs`, `slow_source_pct`, `slow_source_secs`, `max_outage_secs`,
    `same_source_retries`, `stable_after_secs`, `max_switches`, `max_switches_window_secs`, `audio_language`) and
    `circuit` (`source_failures`, `cooldown_secs`, `cooldown_max_secs`, `input_failures`, `input_window_secs`). See
    [Failover Groups & Stream Failover](docs/src/configuration/failover-groups.md).

- **config.yml (`failover_path`) and CLI `--failover`**:
  - Added `failover_path`, the file or directory with the failover files (corrections of automatic failover groups
    and manual groups), relative to the config directory. The CLI argument `--failover <PATH>` overrides it. Without
    either, `failover.yml` is used if it exists, else the directory `failover.d`, else `failover.yml`, which the Web
    UI creates with the first save. See
    [Corrections and own groups](docs/src/configuration/failover-groups.md#corrections-and-own-groups-failover-files).
    Editable in the Web UI on the main configuration page (Failover Path).

- **source.yml (target `options`)**:
  - Added `failover_groups` (default off): `enabled` plus the optional overrides `match_by`, `match_as_ascii`,
    `epg_conflict`, `name_strip_quality`, `policy`, `allow_provider_grace` and `failover`.
- **`library.scan_directories[].follow_symlinks`: follow symlinks in a scan directory.** Default `true`. With `false`,
  the scanner skips symlinks and streaming only serves files whose resolved path lies inside the resolved scan
  directory. The Web UI library settings show it as the **Follow symlinks** column.

- **`plugins.directories` and `TULIPROX_PLUGINS_DIRS`: search plugins in several directories.** Directories are
  searched in order; a plugin id found again in a later directory overrides the earlier one, and installs and uploads
  go to the last directory. Relative entries resolve against the config dir. Unset, the list is `plugins.directory`
  alone, preceded by `/app/plugins` when it exists: container images bundle the official plugins there, so Docker
  searches `[/app/plugins, /app/config/plugins]` and Web UI installs persist on the config volume.
  `TULIPROX_PLUGINS_DIRS` (separated by `,` or the platform path separator) replaces the configured list.

- **`container_extension` is no longer served empty; input option `default_container_extension`.** Movies and series
  episodes whose provider reports none and whose stream URL carries none now publish `mp4`. Stalker portals reveal the
  container only on playback, so their Xtream output carried `"container_extension": ""` and clients such as
  BouquetMakerXtream dropped those items. The input option replaces that default per input (any short alphanumeric
  token such as `mkv`). The value is applied when the playlist is served, so a config change takes effect on the next
  response without a playlist refresh, and it never overrides a provider value or a URL extension. Applies to every
  input type; available in the Web UI input options and validated at config load.

- **api-proxy.yml (`credential_generation`)**: `username`, `password` and `token` each take `length` (default `6`),
  `chars` (default `A-Z0-9`, token `A-Za-z0-9`) and `exclude` (default empty), or an ordered `segments` list of the
  same keys.

- **config.yml (`reverse_proxy.stream`)**:
  - `shared_burst_secs` (default `3`): minimum time in seconds a new viewer of a shared live MPEG-TS stream starts behind
    live, aligned to the newest keyframe arriving at least this many seconds ago (typically 3-5 s behind live instead of
    20-30 s). When the buffer holds no keyframe that old, the viewer starts at the oldest buffered keyframe and can be
    less than this time behind live. `0` sends the whole burst buffer from its oldest byte. `shared_burst_buffer_mb`
    remains the minimum ring size and lag reserve; a larger channel buffer can raise the ring size, and a single chunk
    larger than the ring is kept whole. The same value also sets the start point of a live MPEG-TS stream (shared or
    direct) and of a failover member spliced in on a switch: tuliprox holds the provider's start-up burst and starts at
    most this many seconds of media behind the newest PCR. Editable in the Web UI under Reverse Proxy → Stream.
  - `hls_wrap_media_playlist` (default `true`): answers a proxied live HLS entry request whose provider returns a media
    playlist with a single-variant master playlist, so playlist refreshes keep their provider account across client
    IP changes. Applies only while the shared HLS cache is off for the target. Disable it for players that mishandle a
    master playlist. Editable in the Web UI under Reverse Proxy → Stream.
  - `provider_affinity_ttl_secs` (default `120`): seconds a playback keeps preferring its last provider after the
    reconnect window has ended. It reserves no capacity. `0` ends the preference together with the reconnect window;
    values above `86400` are rejected. Editable in the Web UI under Reverse Proxy → Stream.

- **Runtime diagnostics (environment variables)**:
  - `TULIPROX_WATCHDOG` (default unset = off) is a mode selector: `1` (`true`/`on`/`yes`/`enabled`) observes and logs
    stalls, `2` (`restart`) additionally exits the process after the stall persists so a supervisor restarts it.
  - `TULIPROX_WATCHDOG_HEARTBEAT_MS` (default `1000`), `TULIPROX_WATCHDOG_STALL_MS` (default `10000`),
    `TULIPROX_WATCHDOG_RELOG_MS` (default `30000`) and `TULIPROX_WATCHDOG_RESTART_GRACE_MS` (default `30000`): heartbeat
    cadence, stall threshold, re-log interval and restart grace.
  - `TULIPROX_TOKIO_CONSOLE` (default unset): set to `1` to start the console subscriber in a `tokio-console` build.

- **source.yml (target `options`)**:
  - Added optional `clear_invalid_epg_ids` (`bool`, default `false`) to clear unresolved live-channel EPG IDs after EPG
    matching and final mappings without removing playlist entries. The legacy name `required_epg` is accepted while
    reading existing configuration and is rewritten as `clear_invalid_epg_ids` when serialized.

- **config.yml (`video.download.recording`)**:
  - Added `enabled` (`bool`, default `true`): master switch for the DVR. When `false` the REST routes answer
    `501 recording_disabled`, the rule scheduler and supervisors idle, the WebSocket serves no recording data, and the
    sidebar entries are hidden. An absent `recording:` block still means "defaults", so upgrading never silently
    disables a DVR that was already in use.
  - Added `container_format` (`mpegts` | `matroska` | `mp4`, default `mpegts`): the muxer ffmpeg writes. Recordings
    were previously hard-coded to MPEG-TS regardless of the source codecs. MPEG-TS remains the default because it
    survives truncation — a recording killed mid-stream still plays.
  - Added `retention.sweep_interval_secs` (`u64`, default `3600`): cadence of the age/count retention sweep,
    independent of `disk.cleanup_interval_secs`, which paces the watermark check.
  - Added a `notifications` block governing the new lifecycle-notification outbox: `outbox_buffer` (default `1024`,
    fixed at startup), `max_attempts` (default `6`), `backoff_initial_secs` (default `5`), and `backoff_max_secs`
    (default `900`).
  - Startup now warns when the DVR is enabled with no retention policy, no disk watermarks, and no quota, since
    nothing then bounds recording disk usage.

- **source.yml (target `options.epg_output`)**:
  - Added optional `lowercase_ids` (`bool`, default `false`) to canonicalize technical EPG IDs with ASCII lowercase
    consistently across visible M3U `tvg-id`, Xtream `epg_channel_id`, XMLTV `<channel id>` / `<programme channel>`
    references, EPG API responses, and target EPG storage keys after a full target refresh. Disabled targets retain
    their existing source-case storage keys and ordering.
  - Added optional `lowercase_xmltv_display_names` (`bool`, default `false`) to lowercase only XMLTV `<display-name>`
    values during serialization; playlist names and programme metadata remain unchanged, and no persisted rebuild is
    normally required.
  - Both options are disabled by default, so existing visible outputs remain unchanged. Changing `lowercase_ids`
    requires a full target refresh, and clients may need to re-index EPG data once after visible IDs change.
- **config.yml (main)**:
  - Added `interner_gc_interval_secs`: interval in seconds between background string interner GC checks.
  - Added `interner_gc_min_pool_size`: minimum interned-string pool size required before background interner GC runs.
  - Added `custom_stream_response_enabled` (`bool`, default `true`): when `false`, the 6 fallback custom-video
    factories (`channel_unavailable`, `user_connections_exhausted`, `provider_connections_exhausted`,
    `low_priority_preempted`, `user_account_expired`, `panel_api_provisioning`) skip the configured
    MPEG-TS video and the call sites return `custom_stream_response_error_status` instead of an infinite
    200 OK loop. Use this behind a reverse proxy with `proxy_intercept_errors on;` to allow dead channels
    to be severed instead of pinning sockets open. The field lives in the main config (next to
    `custom_stream_response_path` / `custom_stream_response_timeout_secs`) rather than under
    `reverse_proxy.stream` because it is a custom-stream-response behaviour toggle, not a reverse-proxy
    behaviour setting.
  - Added `custom_stream_response_error_status` (`u16`, default `502`): HTTP status code returned when
    `custom_stream_response_enabled` is `false`. Must be a 4xx or 5xx code (`ConfigDto::prepare()` rejects
    anything else; `0` is silently clamped to the default `502`). Operators can match the code to their
    Nginx `proxy_intercept_errors on;` rules.
  - Added `event_channel_capacity` (`u32`, default `256`, clamped to at least `1`): capacity of the internal event
    broadcast channel. It was previously hardcoded at `10`, which a playlist refresh routinely outruns — a subscriber
    that awaits I/O per event falls behind within one target. Drops are visible at `GET /api/v1/events/stats`.
- **config.yml (`reverse_proxy.stream`)**:
  - Added `admission_strategies` (optional list): ordered list of admission strategy rules.
    Available strategies: `evict_user_same_ip_oldest`, `evict_user_same_ip_latest`, `evict_user_oldest`, `evict_user_latest`,  
    `grace_instant_stream`, `grace_hold_stream`.
- **config.yml (`messaging`)**:
  - `notify_on` is now a list of glob patterns over dotted event ids (`*`, `recording.*`, `provider.*.expired`, and a
    leading `!` to exclude). Legacy `MsgKind` names still parse and are normalized on the next save.
  - Added an `ntfy` channel: `url`, `topic`, optional `token`, optional `templates`, optional `routing`.
  - Added a `gotify` channel: `url`, `token`, optional `templates`, optional `routing`.
  - Added a `slack` channel: `url` (incoming webhook), optional `templates`, optional `routing`.
  - Added a `command` channel: `program`, optional `args`, optional `timeout_secs`, optional `templates`, optional
    `routing`. The program is executed directly, not through a shell, and receives the event JSON on stdin.
  - Added `rest.signing_secret` (optional): enables HMAC-SHA256 signing of `{timestamp}.{body}`, sent as
    `X-Tuliprox-Signature`.
  - Added an optional per-channel `routing` block on all eight channels. An absent block inherits the global
    subscription:
    - `notify_on` (list of glob patterns): overrides the global subscription for this channel.
    - `min_severity` (`info` | `warn` | `error` | `critical`): drops anything below it.
    - `quiet_hours` (`HH:MM-HH:MM`, local time): notifications inside the window are **deferred** by the outbox, never
      dropped. An entry is only held while every still-pending channel is asleep.
    - `max_per_hour` (`u32`): circuit breaker. On reaching it the channel sends one "suppressing further notifications"
      message and then goes quiet for the rest of the hour.
    - `dedup_window_secs` (`u64`): suppresses a repeated `dedup_key` for this many seconds. Generalizes the disk
      alert's `repeat_interval_secs`, which was previously available to nothing else.
  - Templates are now supported on every channel including Pushover, keyed by event id wire name, and every template
    receives a uniform `event.*` context alongside every legacy top-level key, so templates written against the
    documented examples render identically.

- **config.yml (`messaging.disk_alert`)**:
  - Added optional `disk_alert` block to enable disk-usage alerts via the existing messaging channels. The
    background monitor in `backend/app/src/api/sys_usage.rs` samples the current working directory's mount on
    every fixed 2-second tick and feeds each sample to the `DiskAlertMonitor` state machine
    (`backend/app/src/api/sys_usage.rs::DiskAlertMonitor`).
  - Fields:
    - `warn_percent` (`f64`, default `80.0`): percent-used at or above which the `Warn` level is reached.
      Must be in `[0, 100]`.
    - `critical_percent` (`f64`, default `95.0`): percent-used at or above which the `Critical` level is
      reached. Must be `> warn_percent` and in `[0, 100]`. The `prepare()` step rejects values that violate
      these bounds.
    - `repeat_interval_secs` (`u64`, default `3600`): re-arm interval in seconds. While the disk stays in
      the same alert state, the alert is **re-sent** after this many seconds. This is **not** the sampling
      interval — sampling is a fixed 2s and is not currently configurable. So if the disk is at 87% for 3
      hours with the default `repeat_interval_secs: 3600`, three `Warn` notifications are sent (one per
      hour), not one transition-only notification.
  - The state machine emits a `DiskAlert` whenever the level is non-Normal **and** (`state_changed` **or**
    `rearm_elapsed`); the level-transition-only behaviour of the original prototype was intentionally
    removed because long-running full-disk situations were going unnoticed.
  - Templates can override the default text per channel via
    `messaging.<channel>.templates.disk_alert_warn` / `disk_alert_critical` / `disk_alert_normal`.
- **api-proxy.yml (`user.credentials[]`)**:
  - Added `output_clusters` (optional list, default effective behavior `all`): restricts a user to `live`, `vod`,
    and/or `series` on the assigned target. If no cluster is selected, the filter is inactive and all clusters are
    served.
- **config.yml (`web_ui`)**:
  - Added `landing_page` (optional, default `dashboard`): initial view after login.
  - Added optional `stream_info` block to hide specific fields in the active stream display:
    - `hide_group`
    - `hide_ip`
    - `hide_country`
    - `hide_shared`
    - `hide_duration`
    - `hide_bandwidth`
    - `hide_transferred`
    - `hide_player`
    - `hide_user_comment`
    - `hide_epg`
- **config.yml (`log`)**:
  - Added `runtime_config_report_enabled` (bool, default `false`): enables full runtime config dump at startup.
  - Added `runtime_config_report_format` (`yaml` | `json`, default `yaml`): output format for the runtime config report.
- **source.yml (`providers`)**:
  - Added `provider_url_selection_policy` (`resume_last_working` | `restart_from_first`, default `resume_last_working`):
    controls URL selection behavior after provider failover.

- **config.yml (`reverse_proxy`)**:
  - Added `qos_aggregation` (optional) with:
    - `enabled` (`bool`)
    - `interval_secs` (`u64`)
- **config.yml (`reverse_proxy.geoip`)**:
  - Added `unavailable_policy` (`deny` | `allow`, default `deny`).
  - `deny` keeps country-based `network_access` restrictions closed when GeoIP is disabled, missing, or not loaded.
  - `allow` is an explicit risk acceptance that allows country-based `network_access` restrictions only when GeoIP is
    unavailable. CIDR-only misses, unknown countries, and country mismatches still deny.
- **api-proxy.yml (`user.credentials[].network_access`)**:
  - Added optional per-user network restrictions:
    - `allowed_networks`: CIDR ranges such as `192.168.0.0/16` or `10.0.0.1/32`.
    - `allowed_countries`: ISO-style country codes resolved through GeoIP.
  - The rules use OR semantics: any matching CIDR or country allows the request.

- **config.yml (`metadata_update.imdb`)**:
  - Added `enabled` (bool, default `false`), `url` (string, default
    `https://datasets.imdbws.com/title.ratings.tsv.gz`, empty uses the default), `min_votes` (int, default `1000`),
    `rating_source` (`imdb_then_provider` | `imdb` | `provider`, default `imdb_then_provider`) and `replace_rating`
    (bool, default `false`). See
    [IMDb Ratings](docs/src/configuration/metadata-update.md#5-imdb-ratings-imdb).
  - Added the schedule type `ImdbRatingsUpdate` (aliases `imdb_ratings_update`, `imdb`) to refresh the IMDb ratings
    table. It requires `metadata_update.imdb.enabled: true`; a daily run is the recommended default.

## 🛠 Maintenance 3.4.0

- **Docker images ship FFmpeg 9.0.2.** The bundled static `ffmpeg`/`ffprobe` moved from 7.1 to 9.0.2, and the
  resource build uses FFmpeg 9.0. The `ffprobe` JSON fields that Tuliprox reads are unchanged.

- **Release builds use pinned, reproducible inputs.** All GitHub Actions, Docker base images and the `cross` build
  images (`docker/cross/`, referenced by `Cross.toml`) are pinned to a digest, and Dependabot proposes weekly updates
  for them against `develop`. The release workflow builds first and then pushes the version commit and tag
  atomically. It refuses to publish when the branch moved during the build.

- **Fixed version rules for releases.** Every `develop` build raises the patch version, so a `develop` version never
  ends in `.0`; after a master release it continues at `X.Y.1`. Every `master` build raises the minor version with
  patch 0. Both skip versions whose tag already exists, and a re-run of a tagged commit reuses its version. After a
  master release, CI merges the release into `develop` so the next release pull request does not conflict on the
  version lines; when master changed more than the version in `Cargo.toml`, `Cargo.lock` or `frontend/Cargo.toml`,
  CI stops and asks for a manual merge. Pull request CI now also runs for pull requests into `master`. The manual
  `Version bump` input of the Docker workflow is removed.

- **GitHub releases are built by CI.** A merge into `master` publishes the release with one bundle per platform:
  `x86_64-unknown-linux-musl`, `aarch64-unknown-linux-musl` and `armv7-unknown-linux-musleabihf` as `.tar.gz`, and
  `x86_64-pc-windows-gnu` as `.zip`, each with a `.sha256` file. A bundle contains the binary, `web/` and
  `resources/`, the same files as the Docker image. Pull request CI checks the armv7 and Windows targets with
  `cross check`, so a target that no longer builds fails before the merge. The local `bin/release.sh`,
  `bin/inc_version.sh` and `bin/build_cross_toolchains_darwin_images.sh` are removed.

- **`make pre-merge-check` and `make i18n-check`.** `pre-merge-check` runs the architecture gates, clippy, the
  locale key check and the workspace tests on a merged tree. `i18n-check` (`bin/check-i18n.sh`) lists every missing
  and extra translation key of every locale at once; duplicate keys stay covered by the frontend locale test.

- **Pull requests get a Gitleaks privacy scan.** CI scans every pull request commit with `.gitleaks.default.toml`.
  The optional pre-push hook in `.githooks/` runs the same scan locally, plus private `.gitleaks.*.toml` rules; see
  `.githooks/README.md`. CI runs the workspace tests with the `dev-slim` profile (`make test-slim`).

- **`AppState` groups the recording handles and wraps the network-access checks.** The recording queue and the provider
  capacity live in `AppState.recording` (`RecordingState`). `AppState::check_network_access`,
  `try_check_network_access`, `check_permission_and_network_access`, `resolve_api_user_context` and `update_geoip_db`
  pair the configuration with its GeoIP store, so the endpoints no longer pass both. The unused `cache_playlist` and
  `get_connection_permission` pass-throughs are removed.

- **`ClusterFlags` is built on `create_bitset!`.** It was the last user of the `bitflags` crate, which is removed
  from `shared`. The API and the persisted `[live,vod]` form are unchanged.
- **Testkit scenarios can pause and tune reconnect windows.** A step with only `pause_millis` (1 to 300000) idles the
  scenario, and `policy_contract` accepts `hls_session_ttl_secs` and `provider_affinity_ttl_secs`. The new scenario
  `m3u-hls-provider-affinity-after-lease-expiry` uses both to prove that a returning HLS playback stays on its
  fallback account after its reconnect window lapsed and falls back to priority selection once the affinity ended.

- **The testkit can now drive a Stalker/Ministra input.** The fixture origin emulates a portal
  (`handshake`, `get_profile`, `get_genres`, `get_ordered_list`, `create_link`), a scenario selects it with
  `input_type: stalker` plus a `stalker:` block (MAC, MAG preset, scripted `create_link` refusals), and the
  generated `source.yml` points the input at it. Playback resolution is asserted where it is observable — on the
  portal: `assert_origin` gained `stalker_handshakes_at_least`, `stalker_create_links_at_least`,
  `stalker_token_refusals_at_least` and `stalker_create_link_markers` (set comparison, so a playback that resolved
  another catalog item's command fails). Three scenarios use it: `stalker-live-resolution` (each channel resolves
  through its own stored `cmd`), `stalker-session-refused-once` (a stale-session refusal is recovered by a
  re-handshake and retry; fails without that recovery) and `stalker-refused-channel-keeps-catalog` (a permanently
  refused channel is reported and the catalog keeps serving the others). The fixture portal answers with a loopback
  stream URL on purpose: the SUT's destination guard refuses it, so the scenarios assert the resolution chain and
  the guard instead of pretending a portal-supplied private URL is playable. Asserting a hard upstream failure
  needed a new expectation, `expect: { http_error: <status> }`.
- **Playlist curation now has a dedicated capability boundary**: matching and ordered membership evaluation live in the
  source-neutral `tuliprox-curation` kernel, while Trakt HTTP/JSON handling translates records at the edge and the
  category-scoped compatibility projector remains separate from membership identity. Existing category identity and
  matching rules remain unchanged; the target-wide selection entry above documents the intentional outcome changes.

- **`AdmissionRequest` bundles the request-scoped admission arguments**: five functions each threaded the same ten
  positional parameters, three of them consecutive bare `bool`s (`use_session_admission`, then
  `activate_unbound_session` a slot later). Call sites read `..., true, Some(session_token), true, guard)` — a shape
  where transposing two arguments still compiles and silently changes which admission check runs. One struct now names
  every field at the call site, and the comment that lived in the parameter list moved onto the field it documents.
  This removes three `#[allow(clippy::too_many_arguments)]` and one `clippy::too_many_lines`.

- **The empty-admission-strategy-list rule is stated rather than implied**: the resolver matched on
  `admission_strategies.is_some()` and then re-unwrapped with `unwrap_or_default()`, so the guard proved something the
  body checked again — and the rule that an explicitly empty list suppresses the `grace_period_millis` fallback while an
  absent list does not was implicit in the arm ordering. Rewritten as a match on `as_ref()` with the distinction
  spelled out. `Some(vec![])` still means "no strategies", not "fall back to grace".

- **Dead admission parameter and a doc block that described a decision that does not exist**: the strategy loop took a
  `kind_for_exhausted` it never read (both callers construct the exhausted result themselves), and the doc block on the
  post-grace fallback listed a `Deny` rule although `AdmissionDecision` only has `NoMatch`, `Grace` and `Evict`.

- **The documented event table is complete again**: eight events registered by the user-lifecycle and auth work —
  `user.created`, `user.updated`, `user.deleted`, the four `auth.*` decisions and `stream.probe.failed` — were never
  given a row, so `every_registered_event_appears_in_the_docs_table` had been failing since before those events landed.
  The rows are generated from the descriptors, so severity and description match the registry exactly. A run of
  twenty-seven spaces left inside the `stream.probe.failed` description by a collapsed wrapped literal is normalised in
  the registry and the table together.

- **The notification bridge stays a routing table**: fourteen new events left `to_notification` doing its own wording
  inline, at 213 lines. Each event's wording moved into a `*_notification` builder beside the three that already
  existed, so the match is one arm per variant with no logic in it, and the "... N more not listed" wording has one home
  shared by both events that carry sampled lists rather than a copy in each.

- **`EventBusStats::Default` is hand-written**: the taxonomy crossed 32 kinds, and the derived `Default` for arrays
  stops there.

- Moved provider-specific M3U, Xtream and Stalker protocol code from the generic utility namespace into dedicated IPTV
  modules.

- **B+Tree v3 persistence engine**:
  - Consolidated the facade, v2 compatibility reader, v3 engine, migration, WAL, sorted index, and stress tests under
    `backend/btree/src/`.
  - Added checksummed 4 KiB Slotted Pages, WAL-before-data in-place updates, verified atomic full replacement, typed
    v1/v2 startup migration, identity-bound sorted indexes, and corruption-reporting iterators.
  - Reused mmap mappings, page validation, and decoded internal routes across cheap `BPlusTreeQuery` clones while
    retaining request-local scratch buffers.
  - Kept stored values up to 512 bytes inline, avoiding one mostly empty 4 KiB overflow page per typical Xtream/M3U
    playlist entry and restoring compact full-scan behavior.
  - Playlist APIs now coalesce small M3U, Xtream, HDHomeRun, XMLTV, JSON, and CBOR fragments into bounded 64 KiB
    response chunks instead of emitting one HTTP body frame per entry.
  - Corrupt individual B+Tree values are logged and skipped when the iterator can safely continue; database-open and
    worker failures remain visible, and failed input-cache opens no longer replace existing Xtream persistence.
  - Classified B+Tree read failures as repository errors
  - Opening a corrupt existing Library database no longer silently produces an empty Library.
- **Shared `FieldWrapper` For Form Inputs**:
  - Extracted the repeated label / field-id / `tp__input-wrapper` scaffolding from the `Input`, `NumberInput`, and
    `TextArea` primitives into a single shared `FieldWrapper` component, reducing duplication while keeping the
    rendered markup and behavior unchanged.

- **Units and identity in the type system**: several classes of value that were bare integers or strings now carry their
  meaning in their type, with no change to the serialized form and no config migration:
  - `Millis` / `Secs` for HLS timing config, applied through the DTO → runtime hop rather than unwrapped at the
    boundary, so a millisecond value can no longer reach a seconds parameter — the two sat two lines apart in the same
    struct as bare `u64`s, and `cache_duration` and `session_idle_timeout` did not carry their unit in their names at
    all.
  - `Bytes` for resolved byte sizes, so a parsed size is distinguishable from any other `u64` and a runtime struct can
    no longer hold an unparsed size by accident.
  - `VirtualId` and `ProviderId` as real newtypes. The same store is keyed by a virtual id on the target path and a
    provider id on the input path, and nothing stopped a lookup in one key space using an id from the other. There is
    deliberately no implicit conversion in either direction. On-disk compatibility is pinned by a B+Tree codec test
    asserting a transparent newtype over `u32` encodes byte-for-byte identically and cross-reads in both directions, so
    existing databases are unaffected and there is no migration.
  - The Xtream store's key space is now a type parameter rather than a runtime tag matched per item inside the insert
    loop, so the two key spaces can no longer be swapped by passing the wrong enum variant.

- **One shape for config preparation and error reporting**:
  - A `Prepare` trait replaces ~98 inherent `prepare`/`validate` methods that had no agreed signature — some took
    nothing, some pattern templates, some a storage dir, a port or a boolean, returning four different result types.
    Because the shape was invisible, the recursive walk was hand-written at every level and a config struct that forgot
    to call its children failed silently at runtime rather than at compile time. Dispatch stays entirely static.
  - `TuliproxError` splits into a `Copy` kind and a message. All 50 variants carried exactly one string, so it was a
    category tag beside a message encoded as an enum — costing a 50-arm accessor and a second 50-name list that had to
    be kept in sync by hand, and making the category impossible to compare, store or return on its own. The 755
    construction sites are untouched.
  - A `Clock` seam replaces 14 character-for-character copies of `current_time_millis` across two crates. It is meant to
    be held as a generic parameter defaulted to a zero-sized type, never as a trait object; a test asserts owning one
    leaves a struct's layout unchanged.

- **Single-sourced relations that were written down more than once**:
  - The item-type-to-cluster relation existed in three places with nothing keeping them in agreement, and its conversion
    was total while returning a `Result` — a phantom error that had spread defensive fallbacks to 17 call sites across
    four crates. All 17 drop their fallback.
  - Genre access was a four-arm match written out five times; it is now two methods.
  - The mapper and counter field allow-lists are typed rather than string lists, which also collapsed a duplicated EPG
    channel-id entry that existed only to cover both accepted spellings.
  - Three macros generating by-name field accessors are gone. One of them — an ~80-line prefix-matched lookup for Xtream
    cover and backdrop resources — turned out to have no callers at all and was deleted rather than ported.

- **Provider fetches have one shape**: the three provider families were modelled three different ways and each returned
  a differently-shaped tuple, so the dispatcher was a ninety-line match whose eight arms hand-assembled a six-element
  tuple, padding fields their provider does not produce with literal zeros and then destructuring by position — two of
  the six elements were dead on arrival. One trait with one named result type replaces it, dispatch stays a statically
  dispatched match, and the two unsupported input types now carry their reason.

- **Stalker client seams and test coverage**: the Stalker API client owned its HTTP client and read the system clock
  directly, which put every interesting decision it makes behind a live portal — the module docs conceded outright that
  no HTTP requests are issued from unit tests. Both are now type parameters defaulted to the production implementation,
  neither introducing a vtable or an allocation. Nine tests now cover paths that previously had no way to be reached at
  all, including a portal refusal hidden inside a `200 OK`, an over-cap body being refused rather than buffered,
  endpoint-candidate failover in priority order, and a session ageing past its TTL on a clock that can be advanced.
  Expiry rules — session staleness, cookie `Max-Age`, and the Xtream account-expiry warning — now take the instant as a
  parameter rather than reading the clock, so the cookie boundary is asserted at the exact second it flips and the
  three-day expiry window has tests for all three branches instead of none.

- **Stalker page arithmetic has one home**: the rule for "is this the last catalog page" was written out four times and
  two copies had already drifted in how they measure progress against the advertised total. The two per-row-type page
  parsers collapse into one generic walk as well; they differed only in the row type and both hand-rolled the same four
  envelope shapes.

- **`exec_processing` takes a run object**: it had twelve positional parameters, seven of them `Option`, so a call site
  was a wall of `None`s where the reader had to count commas and the compiler could not catch two same-typed arguments
  being swapped. The CLI path is now a single constructor call.

- **Workspace dependency edges reduced from 78 to 75**: the DVR crate no longer depends on the streaming-session
  runtime (the event bus was the only thing it wanted, and a trait bound is not a dependency), and neither the IPTV nor
  the processing crate depends on the messaging crate any more — emitting an event is not knowing how it is delivered.

## 3.3.0 (2026-04-02)

## ⚠️ Breaking Changes 3.3.0

- `working_dir` in `config.yml` renamed to `storage_dir`.
- **Global Input Definitions**: To align input definitions with the SourceEditor, inputs are now defined globally in the `inputs` section of the
  config file. Each source can reference one or more inputs by their name in the `inputs` attribute.
- **Data Format Migration**: Due to heavy refactoring, the old data format is invalid. You need to clean your `data` folder and update the playlists.
- **B+Tree Storage Format**: Storage format has changed to a more efficient Slotted Page architecture.
  - **Index optimization**: Added index to B+Tree to accelerate queries without tree traversal.
  - **TargetIdMapping Optimization**: Refactored to use disk-based B+Tree operations, eliminating startup latency.
  - **B+Tree Header Metadata**: Implemented efficient `BPlusTreeMetadata` Enum to persist `VirtualId` counter directly in the database header.
  - **Fast Initialization**: `TargetIdMapping` now conditionally loads the tree, achieving near-instant startup for established databases.
- **Configuration Renames**:
  - `threads` attribute in `config.yml` renamed to `process_parallel` (boolean).
  - Added mandatory `rewrite_secret` to `reverse_proxy` config for stable resource URLs.
  - Removed `forced_retry_interval_secs`.
  - FFprobe settings moved from `video.*` to `metadata_update.ffprobe.*`.
  - `metadata_update.ffprobe.analyze_duration` and `metadata_update.ffprobe.live_analyze_duration` now require explicit unit suffixes (`s|m|h|d`).
  - **`library.metadata.path` moved to `metadata_update.cache_path`** (default `metadata`).
    The TMDB cache is now shared across all metadata resolution paths (Xtream VOD/Series and local library).
    Remove `path` from `library.metadata` in your `config.yml` and set it under `metadata_update` instead:

    ```yaml
    # Before
    library:
      metadata:
        path: /data/library_metadata
        fallback_to_filename: true
    ```

    ```yaml
    # After
    metadata_update:
      cache_path: /data/library_metadata  # moved here

    library:
      metadata:
        fallback_to_filename: true
    ```
  
- **Input Batch URL Scheme**: Batch input URLs now use the `batch://` scheme instead of `file://`.
  `file://` is no longer accepted for batch CSV definitions. Update your `source.yml`:

    ```yaml
    # Before
    inputs:
      - type: xtream_batch
        url: 'file:///home/tuliprox/config/batch.csv'
    ```

    ```yaml
    # After
    inputs:
      - type: xtream_batch
        url: 'batch:///home/tuliprox/config/batch.csv'
    ```

  Local paths without a scheme (`/path/file.csv`, `./file.csv`) continue to work.
  The `batch://` scheme clearly distinguishes batch alias files from provider `file://` URLs.
- **DNS Resolved Persistence**: `dns.resolved` has been removed from `source.yml` and the `ProviderDnsDto`.
  Resolved IPs are now persisted separately in `{storage_dir}/provider_dns_resolved.json`.
  This eliminates hot-reload interference caused by DNS refresh cycles writing to `source.yml`.
  DNS caches are automatically carried over during config hot-reloads.
- **Input Batch Changes**: `name` attribute is now mandatory for input type batch to ensure stable playlist UUIDs.
- **Favorites Redesign**: Replaced implicit `create_alias` with explicit `add_favourite(group_name)` script function.
  - **EpgSmartMatch**: Field `name_prefix` syntax needs to be changed from  `name_prefix: !suffix "."` to `name_prefix: { suffix: "." }`.
  - **Sort**: Sort can now use filter to sort specific entries.

    ```yaml
    
      sort:
        match_as_ascii: true
        rules:
          - target: group
            field: group
            filter: Input ~ "provider_1"
            order: asc
          - target: channel
            field: caption
            filter: Group ~ "!US_TNT_ENTERTAIN!"
            order: asc
            sequence:
              - "!CHAN_SEQ!"
              - '(?i)\bHD\b'
              - '(?i)\bSD\b'
      ```

  - Trakt api config field `key` is now `api_key`. Added `user_agent` field to Trakt api config
  - resolve_vod_delay and resolve_series_delay are now merged as resolve_delay, added `probe_live` and `probe_live_interval_hours` for live stream
    probing.

      ```yaml

       # Before (deprecated)
       output:
       - type: xtream
         resolve_vod: true
         resolve_vod_delay: 500
         resolve_series: true
         resolve_series_delay: 2
      ```

      ```yaml

       # After (new consolidated)
       output:
       - type: xtream
         resolve_vod: true
         resolve_series: true
         resolve_delay: 2  # Single delay for all resolution types
       ```

## 🌟 New Features 3.3.0

- **Role-Based Access Control (RBAC)**: Replaced the binary admin/non-admin model with fine-grained, group-based permissions.
  - **14 permissions** across 7 domains (`config`, `source`, `user`, `playlist`, `library`, `system`, `epg`),
    each with independent `.read` and `.write` grants.
  - **Group management** via `groups.txt` — define custom roles (e.g., `viewer`, `source_manager`)
    with specific permission sets.
  - **Extended `user.txt` format** — users can now be assigned to one or more groups
    (`username:hash:group1,group2`). Missing group field defaults to `admin` for backward compatibility.
  - **Compact JWT encoding** — permissions are resolved at login and stored as a `u16` bitmask in JWT claims.
    Backend middleware checks permissions via single-instruction bitwise tests.
  - **Password-version tracking** — `pwd_version` in JWT enables automatic token invalidation when a user's password changes.
  - **Backend permission middleware** — per-route `require_permission()` guards replace the old blanket admin check. The backend is the security boundary.
  - **RBAC management API** — CRUD endpoints for web UI users and groups (`/api/v1/rbac/users`, `/api/v1/rbac/groups`, `/api/v1/rbac/permissions`).
  - **Frontend permission gating** — UI elements (buttons, menu items, views) are cosmetically hidden based on the user's resolved permissions.
  - **RBAC admin panel** — new Web UI page with tabbed user/group management, permission checkbox grid, and write-without-read warnings.
  - **No-access page** — users with zero permissions see a friendly "no access" screen instead of an empty dashboard.
  - **Built-in `admin` group** — reserved, always grants all permissions (`*`), cannot be deleted or modified.
- **User Connection Priority**: API users now carry a `priority` field (type `i8`, nice-style: lower value = higher priority, default `0`, probe `127`).
  When all provider slots are occupied and a higher-priority user connects, the lowest-priority active connection on that provider is
  evicted (oldest first when tied). Only connections with exactly one active listener are eligible for eviction; shared connections
  with multiple listeners are not interrupted. Equal priority never evicts equal priority — the new connection is rejected normally
  (with grace-period rules applied as before). User `max_connections` limits are unaffected.
- **Configurable Probe Priority**: Stream-probe tasks (`probe_live`, `probe_vod`, `probe_series`) now run with a configurable priority
  instead of a fixed internal constant. Set `metadata_update.probe.user_priority` (default `127`, i.e. lowest priority) to control how
  aggressively active users can preempt probe connections.
- **User DB Schema Migration V3**: The `api_user.db` file is automatically upgraded to V3 format (adds `priority` field) on first startup.
  A `.userdb_mergeto_v3` guard file is created so config-driven user merges are skipped while the DB is the authoritative source.
- **Background Metadata Queue**: Metadata resolution (VOD/Series) and stream analysis are now queued per input and processed in the background when
  provider connections are idle. This prevents "No Connections" errors for active users during playlist updates.
- **Stream Probing**: Added support for probing streams (`probe_live|vod|series`) to determine codecs and resolution. This runs as a low-priority
  background task.
- **Discord Notifications**: Support for Discord notifications via webhooks with optional Handlebars templates.
- **Enhanced REST Messaging**: Support for custom HTTP methods, headers, and Handlebars templating.
- **Local Library Module**: Comprehensive local video file scanning and metadata management.
  - Recursive scanning, automatic classification, and NFO/TMDB metadata resolution.
  - Incremental scanning and virtual ID management.
- **Panel API Integration**: Optional integration to renew expired input accounts or provision new accounts to ensure a minimum valid input accounts.
- **Playlist Caching**: Added `cache_duration` to inputs, allowing configurable provider playlist cache times during subsequent updates (e.g., `60s`,
  `5m` `12h`, `1d`).
- **Staged Cluster Source Routing**: Added per-cluster staged routing for Xtream inputs.
  You can now decide cluster-wise whether `live` / `vod` / `series` is loaded from staged input, main input, or skipped.
  Skip flags (`xtream_skip_live|vod|series`) remain highest priority and always force skip.
- **Database Viewer**: New CLI flags `--dbx` and `--dbm` to inspect internal database content.
- **Home Directory Override**: Added `--home` (`-H`) CLI argument to set the base directory for config, data, backup, and downloads.
- **Added `disk_based_processing`**: (boolean, default `false`) to `config.yml`. When enabled, input playlists are processed from disk instead of
  memory.
- **User-Agent `default_user_agent`**: Ensures that outgoing requests always pass a default user agent.
- **FFprobe Integration**: Added capability to probe streams for codec, resolution, HDR (HDR10/HLG/DV), and audio channels using `ffprobe`. Probing
  strictly respects provider connection limits. If no slot is available (considering user limits), the item is skipped to prevent provider bans.
- **Metadata Fallback**: Automatically fetches missing TMDB IDs and release dates via the TMDB API if the provider data is incomplete.
- **Streaming**: Added `grace_period_hold_stream` configuration option to delay stream output until grace period connection checks are completed.
- **Provider Failover & Rotation**: Tuliprox supports robust failover mechanisms for streaming providers.
  You can use the special `provider://<provider_name>/...` URL scheme in your configurations. Tuliprox will automatically resolve this to the current
active URL of the specified provider.
  If the current URL fails (e.g., 5xx error, timeout), Tuliprox automatically rotates to the next available URL for that provider.
  It tracks failures and prevents infinite loops by limiting attempts to the number of available URLs.
- Added `epg_request_timeshift: [-+]hh:mm or TimeZone`, example `Europe/Paris`, `America/New_York`, `-2:30`(-2h30m), `+0:15` (15m), `2` (2h), `:30`
  (30m), `:3` (3m)
- **Extended scheduler** to support `Local Library` scans. Scheduler can now trigger automatic library scans alongside playlist updates.
- **Centralized Pattern Templates**: Added a global template collection that is loaded from `config.yml -> template_path` (file or directory) and shared
  across sources and mappings.
- **Template Backward Compatibility**: Existing inline templates in `source.yml` and `mapping.yml` are still loaded and merged during read/validation.
- **Template-Aware Hot Reload**: File watcher now tracks template files/directories and reapplies sources/mappings when templates change.
- **Setup Validation Improvement**: Setup mode validates source configuration against the global template collection and persists template definitions
  separately.
- Added `-T, --template` to override `template_path` on startup.
- **Metadata Update Runtime Config**: Metadata worker intervals, retry/backoff limits, queue sizing, and probe cooldowns are now configurable through
  a dedicated `metadata_update` config block.
- **Unified Metadata Retry State**: Replaced probe-only retry persistence with a single `metadata_retry_state.db` per input. A single record per
  item now stores retry/cooldown state for `resolve`, `probe`, and `tmdb`.
- **TMDB No-Match Cooldown**: Added explicit TMDB cooldown handling. When TMDB resolve completes successfully but returns no match, TMDB reasons are
  suppressed for that item during cooldown to prevent endless requeue loops.
- **HLS/Catchup Provider Reservations**: Added short-lived provider-account reservations for HLS and catchup playback so follow-up requests can stay
  on the same provider account without holding a real provider slot open between requests. New config fields:
  `reverse_proxy.stream.hls_session_ttl_secs` (default `15`) and `reverse_proxy.stream.catchup_session_ttl_secs` (default `45`).
- **Channel Switch Friendly Reservations**: HLS/catchup reservations can now be taken over immediately by a new stream from the same client identity,
  so channel switching does not have to wait for the reservation TTL to expire.
- **Custom Stream Response Timeout**: Added support to limit how long custom fallback stream responses are served.
  Set `config.custom_stream_response_timeout_secs` to a value `> 0` to auto-stop these streams after N seconds. If unset or `0`, custom responses
  are streamed without timeout.
- Added `reverse_proxy.stream.metrics_enabled` to enable per-stream bandwidth and transferred-bytes metrics in the Web UI streams view.

## 🐛 Fixes 3.3.0

- **Resolve Task Cooldown Persistence**: Resolve retry exhaustion is now persisted and consulted before enqueueing, so unresolved VOD/Series entries
  are no longer recreated on every playlist refresh only to be skipped later in the worker.
- **Probe Handle Capacity Leak**: Fixed provider-slot leaks when internal probe tasks timed out, were dropped, or were preempted. Capacity is now
  released reliably even when the underlying probe task does not complete normally.
- **Immediate Probe Preemption**: Higher-priority stream requests now cancel lower-priority probe tasks immediately instead of leaving a grace window
  where the probe could continue holding upstream resources.
- **Anonymous Socket Cleanup**: Tracked anonymous incoming sockets are now pruned automatically after a TTL so stale UI/API keepalive registrations do
  not remain visible forever in active-socket statistics.

## ⚙️ New Settings 3.3.0

- **config.yml (`web_ui.auth`)**:
  - Added `groupfile` (optional, default: `groups.txt` in same directory as `userfile`): path to the RBAC group definitions file.
- **`user.txt`** (extended format, backward compatible):
  - Format is now `username:argon2_hash[:group1,group2,...]`. The optional third field assigns group memberships.
    Missing third field defaults to the `admin` group for full backward compatibility.
- **`groups.txt`** (new file):
  - Defines permission groups in `group_name:permission1,permission2,...` format.
    The `admin` group is built-in and cannot be defined here. See the configuration docs for the full permission list.
- **api-proxy.yml / Web UI (user)**:
  - Added `priority` (`i8`, default `0`) to user credentials. Lower value = higher priority (nice-style).
    Configurable via Web UI user editor. Negative values are valid and represent higher-than-default priority.
- **config.yml**:
  - Added `custom_stream_response_timeout_secs` (`u32`, default `0`): maximum duration in seconds for custom stream response videos.
    `0` disables the timeout and keeps existing behavior.
  - Added `metadata_update.probe.user_priority` (`i8`, default `127`): priority assigned to probe connections.
    Probe tasks run at the lowest priority by default; reduce this value to give probes more connection access.
  - Added `metadata_update` (optional) with grouped sections: `log`, `resolve`, `probe`, `ffprobe`, `tmdb`.
  - Added `metadata_update.cache_path` (default `metadata`): shared storage directory for TMDB cache and metadata files
    (moved from `library.metadata.path`).
  - Added `metadata_update.no_change_cache_ttl_secs` (default `3600`): TTL in seconds for the no-change
    deduplication cache used by background metadata resolve tasks.
  - Added `metadata_update.tmdb.cooldown` (default `7d`) for successful TMDB no-match cooldown behavior.
  - Added `metadata_update.ffprobe.enabled` (default: false), `metadata_update.ffprobe.timeout`, and ffprobe probe/analyze size settings.
  - `metadata_update.ffprobe.analyze_duration` and `metadata_update.ffprobe.live_analyze_duration` require explicit unit suffixes (`s|m|h|d`).
  - FFprobe settings are configured under `metadata_update.ffprobe` (not under `video`).
  - Added `metadata_update.probe_fairness_resolve_burst` (default `200`) to control fairness between resolve and probe tasks.
    After N consecutive resolve-domain tasks, one pending probe-domain task is prioritized to avoid probe starvation.
  - Added `reverse_proxy.stream.hls_session_ttl_secs` (`u64`, default `15`): keeps a short-lived provider-account reservation for HLS sessions.
  - Added `reverse_proxy.stream.catchup_session_ttl_secs` (`u64`, default `45`): keeps a short-lived provider-account reservation for catchup
    sessions and seek/reconnect flows.
  - Added `template_path` (optional): path to a template file (`template.yml`) or directory (`template.d` style).
- **source.yml (input options)**:
  - Added `resolve_tmdb`: Triggers TMDB lookup if ID is missing.
  - Added `probe_stream`: Triggers ffprobe if technical info is missing.
  - Added `probe_delay`: Delay between probe tasks (default `50` seconds).
  - Added `staged.enabled`: Disables/enables the staged input.
  - Added `staged.live_source`: Selects source for Live cluster (`staged` | `input` | `skip`).
  - Added `staged.vod_source`: Selects source for VOD cluster (`staged` | `input` | `skip`).
  - Added `staged.series_source`: Selects source for Series cluster (`staged` | `input` | `skip`).
  - Added staged validation rules:
    - Cluster source rules apply only when `staged.enabled=true`.
    - For Xtream main inputs with staged enabled, at least one cluster source must be `staged`.
    - For staged type `m3u`, `vod_source=staged` and `series_source=staged` are rejected.
- **source.yml (target output)**:
  - Added `probe_live`: Enables background probing for Live TV streams (default disabled).
  - Added `probe_live_interval_hours`: Sets the frequency for re-probing Live TV streams.
  - Added `resolve_background`: Toggles background metadata resolution (default `true`). Set to `false` for blocking, immediate resolution.

## 🛠 Optimizations 3.3.0

- **Quality Tagging**: Generates enhanced filename tags (e.g., `[2160p 4K HEVC HDR TrueHD 7.1]`) for STRM files based on analysis results.
- **Flat Grouping**: When `flat: true` option for STRM output is active, multiple versions (e.g., 4K and 1080p) of the same movie are now safely
  merged over all categories into a single folder based on TMDB ID, compatible with Jellyfin/Emby "Multi-Version" features.

## ⚙️ Engine & Storage Optimizations 3.3.0

- **Slotted Page Architecture**: Improved space utilization and support for variable-length keys.
- **Adaptive LZ4 Compression**: Optimized disk footprint for stored values.
- **Atomic I/O Layer**: Refactored for atomic writes and file locking, ensuring data integrity.
- **B+Tree Compaction**: Reclaim space after deletions or mass updates.
- **Batch Upsert**: Significantly higher throughput during mass inserts/updates.
- **Persistent Value Caching**: Implemented high-performance, thread-safe value caching
- **Compressed Read Optimization**: Caches decompressed values in memory to eliminate redundant decompression overhead during frequent queries.
- **Packed Block Update Optimization**: Caches exact byte offsets within 4KB blocks, enabling direct disk writes for same-size updates and bypassing
  expensive Read-Scan-Modify-Write cycles.
- **Buffer Reuse**: Introduced reusable serialization buffers in `BPlusTreeUpdate` to minimize heap allocations during write operations.
- **Configurable Flush Policy**: Added `Immediate`, `Batch`, and `None` flush policies to optimize disk synchronization overhead.
- **Disk-Based Provider Processing**: New `disk_based_processing` config option massively reduces RAM usage by streaming playlist data from disk
  (BPlusTree) during updates.
- **String Interning**: Implemented `Arc<str>` string interning for playlist items to further reduce memory footprint.
- **Zero-Copy B+Tree Scan**: Implemented zero-copy scanning for B+Tree internal nodes, significantly reducing heap allocations and improving random
  read throughput (up to 96k ops/sec).
- **Optimized Key Lookups**: `XtreamRepository` and `M3uRepository` now use zero-copy queries for `u32` keys, enhancing performance for high-traffic
  endpoints.

## 🔍 Mapping & Filtering Enhancements 3.3.0

- **Accent-Independent Matching**: Integrated `match_as_ascii` flag for robust text matching (e.g., "Cinema" matches "Cinéma").
- **Deunicoding Support**: `ValueProvider` and `ValueAccessor` now support on-the-fly deunicoding.
- **Flexible Sorting**: Added `order: none` support to retain source order in mappings.
- **Mapper Loop enhancement**: Updated `for_each` syntax to `variable.for_each((key, value) => { ... })`. Added support for `_` ignored variables in
  loop.

## 💻 WebUI & API 3.3.0

- **Source Editor Integration**: Redesigned UI for global input management and hot-reloading.
- **Messaging Config View**: New UI for configuring Discord and enhanced REST settings.
- **Performance Monitoring**: Added CPU usage display to the dashboard.
- **Stream Table Enhancements**: Added "Copy-To-Clipboard" functions and improved connection monitoring.
- **Streams Table Episode Title**: Stream rows now prefer explicit episode titles instead of falling back to the series name.
- **UX Improvements**: Implemented API-user category selection and better session tracking for HLS.
- **Filter View**: Compacted pretty printing for filters.
- **Mapper View**: Updated to support new `for_each` syntax.
- Added **Stream Buffer** settings (Enabled, Size) to Reverse Proxy configuration UI.
- Added **TMDB** settings (Rate Limit, Cache Duration, Language) and **Metadata Formats** (NFO support) to Library configuration UI.
- Introduced the **Metadata Update** config tab, with FFprobe controls relocated from **Video** into it.
- **Playlist Explorer Resources**: Channel logos (and non-local episode images) are loaded via authenticated same-origin resource endpoints so HTTP
  upstream assets still render behind HTTPS frontends.
- **Local Library Episode Backgrounds**: Local series episode `movie_image` values are now kept as direct TMDB image URLs in series info documents and
  rendered directly in Playlist Explorer.

## 🚀 Performance & Stability 3.3.0

- **Deadlock Resolution**: Fixed a potential deadlock in `ProviderLineupManager::reconcile_connections` by refactoring `DashMap` iterations to use
  snapshots, preventing internal shard locks from being held during async lock acquisition.
- **Connection Reconciliation & GC**: Resolved a critical issue where provider connection counters could leak or become stale during hot reloads.
  Added automatic garbage collection for unused provider records to prevent logical memory buildup.
- **Full Async Runtime**: Transitioned to `#[tokio::main]` and async I/O throughout the entire application.
- **Non-Blocking Operations**: Cache persistence, playlist exports, and config saves moved to async tasks to prevent runtime stalls.
- **Zero-Copy Buffers**: Reduced memory usage for shared stream burst buffers.
- **Improved Connection Handling**: Refactored provider registration to prevent zombie sockets and race conditions.
- **HLS Session Tracking**: Improved session matching to maintain correct active connection counts.
- **Resource Cache**: Avoid blocking runtime, async persistence, robust storage, incomplete downloads deleted.
- **File Operations**: Normalized FileLockManager paths, async playlist persistence, async JSON writers, async EPG exports, async config/API proxy
  saves, async video download queue.
- **M3U Exports**: Stream asynchronously.
- **Logging**: Detailed shared-stream/buffer/provider logging.
- **Connection Failures**: Explicit disconnect on registration failures.
- **API User DB**: Async persistence for user management APIs.
- **Playlist Updates**: Use Tokio tasks for reduced overhead.
- **XMLTV Timeshift**: Stream asynchronously.
- **Healthcheck CLI**: Uses async Reqwest client.
- **Shared Stream Shutdown**: Drops registry locks before releasing provider handles.
- **EPG Icon URLs**: Rewritten in reverse proxy mode.
- **Short EPG**: Served from local disk.
- **EPG Memory Cache**: Added target-scoped in-memory EPG cache (when `use_memory_cache=true`) to reduce disk access for WebUI and short EPG
  lookups.
- **Client Requests**: Extended debug logging for client requests and ID chain.
- **XTream Fixes**: Fixed series/catch-up lookups using `series-info virtual_id`.
- **Cloudflare Header**: Added `cloudflare_header` to reverse proxy `disable_header` settings.
- **Kick Seconds**: `kick_secs` added to `config.yml web_ui` config.
- **Improved connection handling** for users with strict connection limits during streaming operations.
- **Fixed streaming response handling** for specific content types.
- **Enhanced validation of response headers** to prevent invalid values.
- **Corrected request header prioritization logic**.
- **HLS-to-TS Fallback**: Added optional non-HLS fallback path for live streams by forcing direct TS stream endpoints.
- **Fix**: Re-instated EPG Title Synchronization after playlist updates.
- **Optimization**: Significant EPG memory reduction.
- **Optimization**: Improved EPG parsing performance.
- **EPG**: Fixed XMLTV timeshift to correctly apply user-defined timezone offsets in the generated XML output.
- **407 Proxy Authentication Required** fix.

## ⚙️ Messaging Refactoring 3.3.0

- **Structured Messaging**: Transitioned from JSON-string-based notifications to a strictly typed messaging pipeline.
- **Backend Model Migration**: Moved complex messaging models (`WatchChanges`, `ProcessingStats`) from the shared crate to the backend to reduce
  shared-library overhead.
- **Unified API**: Consolidated all notification types into a single, type-safe `send_message` function.
- **Template Improvements**:
  - Added per-message-type templates for Telegram, Discord, and REST messaging channels with support for Info, Stats, Error, and Watch notifications.
  - Renamed template context fields for better clarity (e.g., `event` → `processing`).
  - Improved data accessibility in Handlebars templates with optimized context mapping (e.g., `{{processing.stats}}` or shorthand `{{stats}}`).
  - Implemented template loading from files and HTTP/HTTPS URIs with automatic discovery from configuration directories.
  - Added UI components for managing per-type templates with textarea editor support.

## 3.2.0 (2025-11-14)

- Added `name` attribute to Staged Input.
- Real-time active provider connection monitoring (dashboard + websocket)
- Source editor: block selection, batch-mode UI and automatic layout
- Fixed SSL certificate field binding in configuration view
- More robust connection-state and provider-handle management
- Streamlined event notifications and provider-count reporting
- Added configurable `reverse_proxy.resource_retry` (UI + server) to tune max attempts, base delay, and exponential backoff multiplier for proxied
  resources.
- Multi Strm outputs with same type is now allowed.
- Added new mapper function `pad(text | number, number, char, optional position: "<" | ">" | "^")`
- Added new mapper function `format` for simple in-text replacement like `format("Hello {}! Hello {}!", "Bob", "World")`
- Added `reverse_proxy.stream.shared_burst_buffer_mb` to control shared-stream burst buffer size (default 12 MB).
- Added `movie` as alias for `vod` for type filter. You can now use `Type = movie` as an alternative to `Type = vod`.
- Fixed file locks to avoid race conditions on file operations

## 3.1.8 (2025-11-06)

- Fixed HLS streaming issues caused by session eviction and incorrect headers.
- Catchup stream fix cycling through multiple providers on play.
- Custom streams fix and update webui stream info
- Added TimeZone to `epg_timeshift: [-+]hh:mm or TimeZone`, example `Europe/Paris`, `America/New_York`, `-2:30`(-2h30m), `+0:15` (15m), `2` (2h),
  `:30` (30m), `:3` (3m)
  If you use TimeZone the timeshift will change on Summer/Winter time if its applied in the TZ.
- Fixed: Mappings now automatically reload and reapply after configuration changes, preventing stale settings.
- Search in Playlist Explorer now returns groups instead of matching flat channel list.
- Added `use_memory_cache` attribute to target definition to hold playlist in memory to reduce disc access.
  Placing playlist into memory causes more RAM usage but reduces disk access.
- Added optional `filter` attribute to Output (except HDHomerun-Output).
  Output filters are applied after all transformations have been performed, therefore, all filter contents must refer to the final state of the
playlist.

- Added burst buffer to shared stream
- Telegram message thread support. thread id can now be appended to chat-id like `chat-id:thread-id`.
- Telegram supports markdown generation for structured json messages. simply set `markdown: true` in telegram config.
- Added User-Stream-Connections Table to WebUI
- Enhanced STRM output filenames to include detailed media quality info (e.g., 4K, HDR, x265, 5.1) for easy version distinction.
- Added standardized SSDP (Simple Service Discovery Protocol) and the Proprietary HDHomeRun UDP Discovery Protocol (Port 65001)
- Fixed some session handling issue
- added `reverse_proxy.disabled_header` configuration
  Allows removing selected headers before forwarding requests when acting as a reverse proxy. Configure removal of the referer header, all `X-*`
headers, and additional custom headers.

- !BREAKING_CHANGE! `disble_referer_header` is now part of `reverse_proxy.disabled_header` configuration
- UserTable: Copy credentials to clipboard from user table
- UserTable: Kick user action from streams table
- UserTable: Auto-generated username/password for new proxy users
- Update process uses now streams for data processing.

## 3.1.7 (2025-10-10)

- Added Dark/Bright theme switch
- Resource proxy retries failed requests up to three times and respects the `Retry-After` header (falls back to 100 ms wait)
  to reduce transient HTTP errors (400, 408, 425, 429, 5xx)
- Added `accept_insecure_ssl_certificates` option in `config.yml` (for serving images over HTTPS without a valid SSL certificate)
- VOD streams now use tmdbid from `get_vod_streams` if available, removing the need for `resolve_vod` in STRM generation
- Fixed file length issue in STRM generation
- Fixed empty parentheses issue in series names
- Removed default sorting
- WebSocket now reconnects on disconnect; added WebSocket connection status icon in Web UI
- Added Playlist EPG view with timeline, channels, `now` line, and program details
- EPG data can now be fetched from selected targets and custom URLs
- Faster, more reliable EPG loading via streaming and asynchronous processing, with reduced memory usage and better support for large or compressed
  guides.
- Invalid EPG text data fix
- Added new sidebar entry and icon for quick EPG access
- Added CBOR (binary JSON) support for large API data

## 3.1.6 (2025-09-01)

- EPG Config View added
- Fixed loading users for WebUI from user DB
- Fixed auto EPG for batch inputs
- Fixed EPG URL prepare
- Content Security Policies configurable via config, default OFF
- WebUI Config View editor for config.yml added

## 3.1.5 (2025-08-14)

- Hot reload for config
- New WebUI (currently only readonly)
- Fixed shared stream provider connection count
- Added hanging client connection release
- Added `replace` built-in function for mapper scripts
- Added `token_ttl_mins` to web_auth config to define auth token expiration duration.
- Staged sources. Side-loading playlist. Load from staged, serve from provider.
- Fixed proxy config
- Added Content Security Policy to WebUI

## 3.1.4 (2025-06-17)

- share live stream refactored
- fixed active user count
- fixed hls streaming
- more logs sanitized
- added session key for session management
- added sleep timer  `sleep_timer_mins`  to config.yml
- added mapper script builtin function `template` to access template definitions.

```text

   station_prefix = template(concat("US_", station, "_PREFIX")),

```

If we assume the variable `station` contains the value `WINK`,
this script receives the template with the concatenated name `US_WINK_PREFIX` which should be defined in `templates` section,
and assigns it to the variable `station_prefix`.

- Extended STRM export functionality with:
  - Support for various media tools (Kodi, Plex, Emby, Jellyfin), with consideration for recommended naming conventions and file organization.
  - Optional flat directory structure via 'flat' parameter (nested folder structures are not supported by some media scanners).
- Added Trakt support for XC targets

```yaml
      - name: iptv-trakt-example
        output:
          - type: xtream
            skip_live_direct_source: true
            skip_video_direct_source: true
            skip_series_direct_source: true
            resolve_series: false
            resolve_vod: false
            trakt:
              api:
                key: <my Trakt Client ID>
                version: 2
              lists:
                - user: "linaspurinis"
                  list_slug: "top-watched-movies-of-the-week"
                  category_name: "📈 Top Weekly Movies"
                  content_type: "vod"
                  fuzzy_match_threshold: 80
                - user: "garycrawfordgc"
                  list_slug: "latest-tv-shows"
                  category_name: "📺 Latest TV Shows"
                  content_type: "series"
                  fuzzy_match_threshold: 80
```

## 3.1.3 (2025-06-06)

- Fixed xtream codes series info duplicate fields problem.
- Fixed series info container_extension problem.
- Mapper script can have blocks now.
  For example, you want to write a `if then else` block

```text

  # Maybe there is no station
  station = @Caption ~ "(ABC)"
  match {
     station => {
        # if block
        # station exists
     }
     # optional any match as else block
     _ => {
         # else block
         # station does not exists
     }
  }

```

- New BuiltIn Mapper function `first`. When you use Regular expressions it could be that your match contains multiple results.
  The builtin function `first` returns the first match.

## 3.1.2 (2025-06-02)

- fixed input filter
- fixed epg fuzzy match `match_threshold` default value
- fixed `auto` epg source

## 3.1.1 (2025-05-27)

- fixed m3u api hls handling
- during grace period no data is sent to client.
- splitted config file handling for accurate error messages

## 3.1.0 (2025-05-26)

- !BREAKING_CHANGE! mapper refactored, mapping can be written as a script with a custom DSL.
- !BREAKING_CHANGE! `tags` definition removed from new mapper.
- !BREAKING_CHANGE! removed `suffix` and `prefix` from input config. Use mapper with an input filter instead.
- !BREAKING_CHANGE! custom_stream_response is now `custom_stream_response_path`. The filename identifies the file inside the path
  - user_account_expired.ts
  - provider_connections_exhausted.ts
  - user_connections_exhausted.ts
  - channel_unavailable.ts
    `user_account_expired.ts`: Tuliprox will return a 403 Forbidden response for any playlist request if the user is expired.
    So this screen will only ever appear if someone tries to directly access a stream URL after their account has expired.
- !BREAKING_CHANGE! epg refactored
  - url config is now renamed to sources
  - Added `priority`, priority is `optional`
  - `auto_epg` is now removed, use `url: auto` instead.
  - Added `logo_override` to overwrite logo from epg.

**Note:** The `priority` value determines the importance or order of processing. Lower numbers mean higher priority. That is:
A `priority` of `0` is higher than `1`. **Negative numbers** are allowed and represent even higher priority

```yaml
epg:
  sources:
    - url: "auto"
      priority: -2
      logo_override: true
    - url: "http://localhost:3001/xmltv.php?epg_id=1"
      priority: -1
    - url: "http://localhost:3001/xmltv.php?epg_id=2"
      priority: 3
    - url: "http://localhost:3001/xmltv.php?epg_id=3"
      priority: 0
  smart_match:
    enabled: true
    fuzzy_matching: true
    match_threshold: 80
    best_match_threshold: 99
    name_prefix: !suffix "."
    name_prefix_separator: [':', '|', '-']
    strip :  ["3840p", "uhd", "fhd", "hd", "sd", "4k", "plus", "raw"]
    normalize_regex: '[^a-zA-Z0-9\-]'
```

- Fixed mapper transform capitalize.
- Auto hot reload for `mapping.yml`and `api-proxy.yml`
  To enable set `config_hot_reload: true` in `config.yml`
- Added config.d-style mapping support.
  You can now place multiple mapping files inside a directory like `mapping.d` and specify it using the `-m` option, for example:
  `-m /home/tuliprox/config/mapping.d`
  The files are loaded in **alphanumeric** order.
  **Note:** This is a lexicographic sort — so `m_10.yml` comes before `m_2.yml` unless you name files carefully (e.g., `m_01.yml`, `m_02.yml`, ...,
`m_10.yml`).

- Added `mapping_path` to `config.yml`.
- Added list template for sequences. List templates can only be used for sequences.

```yaml
templates:
  - name: CHAN_SEQ
    value:
      - '(?i)\bUHD\b'
      - '(?i)\bFHD\b'
```

The template can now be used for sequence

```yaml
  sort:
    groups:
      order: asc
    channels:
      - field: caption
        group_pattern: "!US_TNT_ENTERTAIN!"
        order: asc
        sequence:
          - "!CHAN_SEQ!"
          - '(?i)\bHD\b'
          - '(?i)\bSD\b'
```

- added `disable_referer_header` to `reverse_proxy` config
  This option, when set to `true`, prevents tuliprox from sending the Referer header in requests made when acting as a reverse proxy. This can be
particularly useful when dealing with certain Xtream Codes providers that might restrict or behave differently based on the Referer header. Default is
`false`.

```yaml

reverse_proxy:
  disable_referer_header: false
```

## 3.0.0 (2025-05-12)

- !BREAKING_CHANGE! user has now the attribute `ui_enabled` to disable/enable web_ui for user.
  You need to migrate the user db if you have used `use_user_db:true`.
  Set it to `false` run old tuliprox version, then update tuliprox and set `use_user_db:true`and start.
- !BREAKING_CHANGE! all docker images have now tuliprox under `/app`
- !BREAKING CHANGE! bandwidth `throttle_kbps` attribute for `reverse_proxy.stream` in  `config.yml`
  is now `throttle` and supports units. Allowed units are `KB/s`,`MB/s`,`KiB/s`,`MiB/s`,`kbps`,`mbps`,`Mibps`.
  Default unit is `kbps`.
- !BREAKING_CHANGE!  `log` config `active_clients` renamed to `log_active_user`
- !BREAKING_CHANGE! `web_ui config` restructured and added `user_ui_enabled` attribute

```yaml

web_ui:
  enabled: true
  user_ui_enabled: true
  path:
  auth:
    enabled: true
    issuer: tuliprox
    secret: ef9ab256a8c0abe5de92c2e05ca92baa810472ab702ff1674e9248308ceeec92
    userfile: user.txt

```

- `grace_period_millis` default set to 300 milliseconds.
- `grace_period_timeout_secs` default set to 2 seconds.
- Fixed user grace period
- Added `default_grace_period_timeout_secs` to `reverse_proxy.stream` config. When grace_period granted,
  until the `default_grace_period_timeout_secs` elapses no grace_period is granted again.
- Added `method` attribute to input config. It can be set to `GET` or `POST`.
- Added optional `auto_epg` field to `input epg config` for auto-generating provider epg link.
- Added rate limiting per IP. The burst_size defines the initial number of available connections,
  while period_millis specifies the interval at which one connection is replenished.
  If behind a proxy `x-forwarded-for`, `x-real-ip` or `forwarded` should be set as header.
  The configuration below allows up to 10 connections initially and then replenishes 1 connection every 500 milliseconds.

```yaml

reverse_proxy:
  rate_limit:
    enabled: true
    period_millis: 500
    burst_size: 10

```

- Multi epg processing/optimization, auto guessing/assigning epg id's
- Fixed hls redirect url issue
- Added `force_redirect` to target config options. valid options are `live`, `vod`, `series`

```yaml

 options: {ignore_logo: false, share_live_streams: false, force_redirect: [vod, series]}

```

```yaml

epg:
  url: ['http://localhost:3001/xmltv.php?epg_id=1', 'http://localhost:3001/xmltv.php?epg_id=2']
  smart_match:
    enabled: true
    fuzzy_matching: true
    match_threshold: 80
    best_match_threshold: 99
    name_prefix: !suffix "."
    name_prefix_separator: [':', '|', '-']
    strip :  ["3840p", "uhd", "fhd", "hd", "sd", "4k", "plus", "raw"]
    normalize_regex: '[^a-zA-Z0-9\-]'

```

`match_threshold`is optional and if not set 80.
`best_match_threshold` is optional and if not set 99.
`name_prefix` can be `ignore`, `suffix`, `prefix`. For `suffix` and `prefix` you need to define a concat string.
`strip :  ["3840p", "uhd", "fhd", "hd", "sd", "4k", "plus", "raw"]`  this is the defualt
`normalize_regex: [^a-zA-Z0-9\-]`   is the default

```yaml

# single epg

url: 'https://localhost.com/epg.xml'

```

```yaml

# multi local file  epg

url: ['file:///${env:TULIPROX_HOME}/epg.xml', 'file:///${env:TULIPROX_HOME}/epg2.xml']

```

```yaml

# multi url  epg

url: ['http://localhost:3001/xmltv.php?epg_id=1', 'http://localhost:3001/xmltv.php?epg_id=2']

```

- Added `strip` to input for auto epg matching, if not given `["3840p", "uhd", "fhd", "hd", "sd", "4k", "plus", "raw"]` is default
  When no matching epg_id is found, the display name is used to match a channel name. The given strings are stripped to get a better match.
- Fixed chno assignment issue
- Redirect Proxy provider cycle implemented (m3u playlist only cycles when output param `mask_redirect_url` is set).
- Reverse Proxy mode for user can now be a subset
  - `reverse`           -> all reverse
  - `reverse[live]`     -> only live reverse, vod and series redirect
  - `reverse[live,vod]` -> series redirect, others reverse
- `/status` api endpoint moved to  `/api/v1/status` for auth protection
- fixed multi provider VOD seek problem (provider cycle on seek request prevented playback)
- hdhomerun supports now basic auth like <http://user:password@ip:port/lineup.json>
  you need to enable auth in config

```yaml

hdhomerun:
  enabled: true
  auth: true
  devices:
    - name: hdhr1

```

- A new filter field `caption` has been added. This field is used to bypass the `title/name` issue.
  If `caption` is provided, its value is read from `title` if available, otherwise from `name`.
  When setting `caption`, both `title` and `name` are updated.”
- Counter has now an attribute `padding`. Which fills the number like 001.
- Added proxy configuration for all outgoing requests in `config.yml`. supported http, https, socks5 proxies.

```yaml

proxy:
  url: socks5://192.168.1.6:8123
  username: uname  # <- optional basic auth
  password: secret # <- optional basic auth

```

- Added support for regular expression-based sequence sorting.
  You can now sort both groups and channels using custom regex sequences.

```yaml
sort:
  groups:
  order: asc
  sequence:
    - '^Freetv'
    - '^Shopping'
    - '^Entertainment'
    - '^Sunrise'
  channels:
    - field: caption
      group_pattern: '^Freetv'
      order: asc
      sequence:
        - '(?P<c1>.*?)\bUHD\b'
        - '(?P<c1>.*?)\bFHD\b'
        - '(?P<c1>.*?)\bHD\b'
        - '(?P<c1>.*?)\bSD\b'
```

In the example above, groups are sorted based on the specified sequence.
Channels within the `Freetv` group are first sorted by `quality` (as matched by the regex sequence), and then by the `captured prefix`.

To sort by specific parts of the content, use named capture groups such as `c1`, `c2`, `c3`, etc.
The numeric suffix indicates the priority: `c1` is evaluated first, followed by `c2`, and so on.

- Added ip check config
  - url # URL that may return both IPv4 and IPv6 in one response
  - url_ipv4 # Dedicated URL to fetch only IPv4
  - url_ipv6 # Dedicated URL to fetch only IPv6
  - pattern_ipv4 # Optional regex pattern to extract IPv4
  - pattern_ipv6 # Optional regex pattern to extract IPv6

```yaml

ipcheck:
  url_ipv4: https://ipinfo.io/ip

```

## 2.2.5 (2025-03-27)

- fixed web ui playlist regexp search
- added `web_ui_path` to `config.yml`
- added grace period `grace_period_millis`  attribute for `reverse_proxy.stream` in  `config.yml`
  If you have a provider or a user where the max_connection attribute is greater than 0,
  a grace period can be given during the switchover.
  If this period is set too short, it may result in access being denied in some cases.
  The default is 1000 milliseconds (1sec).
- added bandwidth `throttle_kbps` attribute for `reverse_proxy.stream` in  `config.yml`

| Resolution      |Framerate| Bitrate (kbps) | Quality     |
|-----------------|---------|----------------|-------------|
|480p (854x480)   |  30 fps | 819–2.457      | Low-Quality |
|720p (1280x720)  |  30 fps | 2.457–5.737    | HD-Streams  |
|1080p (1920x1080)|  30 fps | 5.737–12.288   | Full-HD     |
|4K (3840x2160)   |  30 fps | 20.480–49.152  | Ultra-HD    |

## 2.2.4 (2025-03-24)

- fixed `connect_timeout_secs:0` prevents connection initiation issue.
- fixed `hdhomerun` and `strm` config check for non-existing username.
- "Breaking CHANGE! Moved `connect_timeout_secs` is global timeout and defiend in config root and not `reverse_proxy.stream`.

## 2.2.3 (2025-03-23)

- variable resolving for config files now for all settings
- hls reverse proxy implemented
- dash redirect implemented (reverse proxy not supported)
- !BREAKING CHANGE! `channel_unavailable_file` is now under `custom_stream_response`,
- New custom streams `user_connections_exhausted` and `provider_connections_exhausted`added.

```yaml

custom_stream_response:
  channel_unavailable: /home/tuliprox/resources/channel_unavailable.ts
  user_connections_exhausted: /home/tuliprox/resources/user_connections_exhausted.ts
  provider_connections_exhausted: /home/tuliprox/resources/provider_connections_exhausted.ts

```

- input alias definition for same provider with same content but different credentials

```yaml
- sources:
  - inputs:
    - type: xtream
      name: my_provider
      url: 'http://provider.net'
      username: xyz
      password: secret1
      aliases:
        - name: my_provider_2
          url: 'http://provider.net'
          username: abcd
          password: secret2
    targets:
      - name: test
```

Input aliases can be defined as batches in csv files with `;` separator.
There are 2 batch input types  `xtream_batch` and `m3u_batch`.
`XtreamBatch`:

```yaml
- sources:
  - inputs:
    - type: xtream_batch
      url: 'file:///home/tuliprox/config/my_provider_batch.csv'
    targets:
      - name: test
```

```csv

#name;username;password;url;max_connections;priority
my_provider_1;user1;password1;http://my_provider_1.com:80;1;0
my_provider_2;user2;password2;http://my_provider_2.com:8080;1;0

```

`M3uBatch`:

```yaml
- sources:
  - inputs:
    - type: m3u_batch
      url: 'file:///home/tuliprox/config/my_provider_batch.csv'
    targets:
    - name: test
```

```csv

#url;max_connections;priority
http://my_provider_1.com:80/get_php?username=user1&password=password1;1;0
http://my_provider_2.com:8080/get_php?username=user2&password=password2;1;0

```

The Fields `max_connections` and `priority`are optional.
`max_connections`  will be set default to `1`. This is different from yaml config where the default is `0=unlimited`

- added two options to reverse proxy config `forced_retry_interval_secs` and `connect_timeout_secs`
  `forced_retry_interval_secs` forces every x seconds a reconnect to the provider,
  `connect_timeout_secs` tries only x seconds for connection, if not successfully starts a retry.

## 2.2.2 (2025-03-12)

- !BREAKING CHANGE! Target options moved to specific target output definitions.

target `options`:

- `ignore_logo`: `true`|`false`,
- `share_live_streams`: `true`|`false`,
- `remove_duplicates`: `true`|`false`,

target output type `xtream`:

- `skip_live_direct_source`: `true`|`false`,
- `skip_video_direct_source`: `true`|`false`,
- `skip_series_direct_source`: `true`|`false`,
- `resolve_series`: `true`|`false`,
- `resolve_series_delay`: seconds,
- `resolve_vod`: `true`|`false`,
- `resolve_vod_delay`: `true`|`false`,

target output type `m3u`:

- `filename`: *optional*
- `include_type_in_url`: `true`|`false`,
- `mask_redirect_url`: `true`|`false`,

target output type `strm`:

- `directory`: *mandatory*,
- `username`: *optional*,
- `underscore_whitespace`: `true`|`false`,
- `cleanup`: `true`|`false`,
- `kodi_style`: `true`|`false`,
- `strm_props`: *optional*,  list of strings,

target output type `hdhomerun`:

- `device`: *mandatory*,
- `username`: *mandatory*,
- `use_output`: *optional*, `m3u`|`xtream`

Example:

```yaml
targets:
  - name: xc_m3u
    output:
      - type: xtream
        skip_live_direct_source: true,
        skip_video_direct_source: true,
      - type: m3u
      - type: strm
        directory: /tmp/kodi
      - type: hdhomerun
        username: hdhruser
        device: hdhr1
        use_output: xtream
    options: {ignore_logo: false, share_live_streams: true, remove_duplicates: false}
```

- The Web UI now includes a login feature for playlist users, allowing them to set their groups for filtering and managing their own bouquet of
  groups.
  The playlist user can login with his credentials and can select the desired groups for his playlist.
- Added `user_config_dir` to `config.yml`. It is the storage path for user configurations (f.e. bouquets).
- New Filter field `input` can be used along `name`, `group`, `title`, `url` and `type`. Input is a `regexp` filter. `input ~ "provider\-\d+"`
- New option `use_user_db` in `api-proxy.yml`. The Playlist Users are stored inside the config file `api-proxy.yml`. When you set this option to
  `true`
  the user are stored in a db file. This is a better choice if you have a lot of users. If you have only a few let it default to `false`
- WebUI playlist browser with tree and gallery mode. Explore self hosted and provider playlists in browser.
- Added HdHomeRun tuner target for use with Plex/Emby/Jellyfin

## 2.2.1 (2025-02-14)

- Added more info to `/status`.
- Refactored unavailable channel replacement streaming.
- Fixed catch up saving.
- Updated readme for creation of unavailable channel video file with ffmpeg for mobiles.
- refactored stream sharing.

## 2.2.0 (2025-02-11)

- !BREAKING CHANGE!  unique `input` `name` is now mandatory, because rearranging the `source.yml` could lead to wrong results without a playlist
  update.
- !BREAKING_CHANGE! `log_sanitize_sensitive_info`  is now under `log` section  as `sanitize_sensitive_info`
- !BREAKING_CHANGE! uuid generation for entries changed to `input.name` + `stream_id`. Virtual id mapping changed. The new Virtual id is not a
  sequence anymore.
- !BREAKING_CHANGE! `api-proxy.yml`  server config changed.

```yaml
server:
  - name: default
    protocol: http
    host: 192.169.1.9
    port: '8901'
    timezone: Europe/Paris
    message: Welcome to tuliprox
  - name: external
    protocol: https
    host: tuliprox.mydomain.tv
    port: '443'
    timezone: Europe/Paris
    message: Welcome to tuliprox
    path: tuliprox
```

- Added Active clients count (for reverse proxy mode users) which is now displayed in `/status`  and can be logged with setting
  `active_clients: true` under `log`section in `config.yml`
- Fixed iptv player using live tv stream without `/live/` context.
- Added `log_level` to `log` config. Priority:  CLI-Argument, Env-Var, Config, Default(`info`)

```yaml

log:
  sanitize_sensitive_info: false
  active_clients: true
  log_level: debug
update_on_boot: false
web_ui_enabled: true

```

- Added new option to `input` `xtream_live_stream_without_extension`. Default is `false`.  Some providers don't like `.ts`  extension, some providers
  need it.
  Now you can disable or enable it for a provider.
- Aded new option to `input` `xtream_live_stream_use_prefix`.. Default is `true`.  Some providers don't like `/live/`  prefix for streams, some
  providers need it.
  Now you can disable or enable it for a provider.
- Added `path` to `api-proxy.yml` server config for simpler front reverse-proxy configuration (like nginx)
- added `hlsr` handling.
- fixed mapper counter not incrementing.
- adding `&type=m3u_plus` at the end of an `m3u` url wil trigger a download. Without it will only stream the result.
- `kodi` `strm` generation, does not delete root directory, avoids unchanged file creations.
  `strm` files now o get timestamp from `addedd`property if exists.
- shared live stream implementation refactored.
- added optional user properties: `max_connections`, `status`, `exp_date` (expiration date as unix seconds).
  If they exist they are checked when `config.yml` `user_access_control` set to true., if you don't need them remove this fields from `api-proxy.yml`
  Added option in `config.yml` the option `user_access_control` to activate the checks. Default is false.
- Added option `channel_unavailable_file` in `config.yml`. If a provider stream is not available this file content is send instead.

```yaml

update_on_boot: false
web_ui_enabled: true
channel_unavailable_file: /freeze_frame.ts

```

## 2.1.3 (2025-01-26)

- Hotfix 2.1.2, forgot to update the stream api code.

## 2.1.2 (2025-01-26)

- `Strm` output has an additional option `strm_props`. These props are written to the strm file.
  You can add properties like `#KODIPROP:seekable=true|false`, `#KODIPROP:inputstream=inputstream.ffmpeg` or `"#KODIPROP:http-reconnect=true`.
- Fixed xtream affix-processed output.
- `log_sanitize_sensitive_info`  added to `config.yml`. Default is `true`.
- added `resource_rewrite_disabled` to `reverse_proxy` config to disable resource url rewrite.
- Fixed series redirect proxy mode.
- Added `pushover.net` config to messaging.

```yaml

messaging:
  pushover:
    token: _required_
    user: _required_
    url: `optional`, default is https://api.pushover.net/1/messages.json

```

## 2.1.1 (2025-01-19)

- added new path `/status` which is an alias to `healthcheck`
- added memory usage to `/status`
- fixed VLC seeking problem when reconnect stream was enabled.
- duplicate field problem for xtream series/vod info fixed.
- fixed docker/build scripts
- fixed xtream live stream redirect bug

## 2.1.0 (2025-01-17)

- Watch files are now moved inside the `target` folder. Move them manually from `watch_<target_name>_<watched_group>.bin` to
  `<target_name>/watch_<watched_group>.bin`
- No error log for xtream api when content is skipped with options `xtream_skip_[live|vod|series]`
- *experimental*:  added live channel connection sharing in reverse proxy mode. To activate set `share_live_streams` in target options.
- Added `info` and `tmdb-id` caching for vod and series with options `xtream_resolve_(series|vod)`.
- The `kodi` format for movies can contain the `tmdb-id` (*optional*). To add the `tmdb-id` you can set now `kodi_style`,  `xtream_resolve_vod`,
  `xtream_resolve_vod_delay`, `xtream_resolve_series` and  `xtream_resolve_series_delay` to target options.
- `kodi` output can now have `username` attribute to use reverse proxy mode when combined with `xtream` output.
- Fixed webUI manual update for selected targets
- Added m3u logo url rewrite in `reverse proxy` mode or with `m3u_mask_redirect_url` option.
- BPlusTree compression changed from zlib to zstd.
- Breaking change: multi scheduler config with optional targets.

```yaml
#   sec  min   hour   day of month   month   day of week   year
schedules:
  - schedule: "0  0  8  *  *  *  *"
    targets:
      - vod_channels
  - schedule: "0  0  10  *  *  *  *"
    targets:
      - series_channels
  - schedule: "0  0  20  *  *  *  *"
```

- Stats have now target information
- Prevent simultaneous updates
- Added target options `remove_duplicates` to remove entries with same `url`.
- Added reverse Proxy config to `config.yml`
- `config.yml` `backup_dir` is now default `backup`. If you want to keep the old name set `backup_dir: .backup`

```yaml

reverse_proxy:
  stream:
    retry: true
    buffer:
      enabled: true
      size: 1024
    connect_timeout_secs: 5
  cache:
    size: 500MB
    enabled: true
    dir: ./cache

```

## 2.0.10 (2024-12-03)

- added Target Output Option `m3u_include_type_in_url`, default false. This adds `live`, `movie`, `series` to the url of the stream in reverse proxy
  mode.
- added Target Output Option `m3u_mask_redirect_url`, default false. The urls are pointed to tuliprox in redirect mode. In stream request a redirect
  response is send. Usefully if you want to track calls in redirect mode.
- fixed xtream api redirect url problem.

## 2.0.9 (2024-12-01)

- Fixed api proxy server url bug

## 2.0.8 (2024-11-27)

- The configured directories `data`, `backup` and `video-download` are created when configured and do not exist.
- set "actix_web::middleware::logger" to level `error`
- masking sensitive information in log
- hls support (m3u8 url, ignores proxy type, always redirect)

## 2.0.7 (2024-11-05)

- EPG is now first downloaded to disk instead of directly into memory, then processed using a SAX parser (slower but reduces memory usage from up to
  2GB).
- Various code optimizations have been applied.
- Regular expression matching in log output is now set to trace level to prevent flooding the debug log.
- Processing stats now include a `took` field indicating the processing time.

## 2.0.6 (2024-11-02)

- breaking change virtual_id handling. You need to clear the data directory.
- new content storage implementation with BPlusTree indexing.
- api responses are now streamed directly from disk to avoid memory allocation.
- fixed scheduler implementation to only wake up on scheduled times.

-

## 2.0.5(2024-10-16)

- input url supports now scheme `file://...` (which is not necessary because file paths are supported). Gzip files are also supported.
- sort takes now a sequence for channel values which has higher priority than sort order
- fixed error handling in filter parsing
- `NOT` filter is now `non greedy`. `NOT Name ~ "A" AND Group ~ "B"` was `NOT (Name ~ "A" AND Group ~ "B")`. Now it is `(NOT Name ~ "A") AND Group ~
  "B"`
- Implemented workaround for missing tvg-ID

## 2.0.4(2024-09-19)

- if Content type of file download is not set in header, the gzip encoding is checked through magic header.
- if source is m3u and stream id not a number, the entry is skipped and logged.
- prefix and suffix was applied wrong, fixed.
- epg timeshift, define timeshift api-proxy.yml for each user as `epg_timeshift: hh:mm`, example  `-2:30`, `1:45`, `+0:15`, `2`, `:30`, `:3`, `2:`
- timeshift.php api implementation
- New Filter `type` added can be uses as  `Type = vod` or `Type = live` or `Type = series`
- Counter in `mapping.yml`. Each mapper can have counters to add counter to specific fields.
- Added new mapper feature `transform`. `uppercase`, `lowercase` and `capitalize` supported.
- Fixed parsing invalid m3u playlist entries like `tvg-logo="[""]"`

## 2.0.3(2024-07-11)

- added  `source` - `input` - `name` attribute to README
- added `chno`  to Playlist attributes.
- `epg_channel_id` mapping fixed

## v2.0.2(2024-05-28)

- Added Encoding handling: gzip,deflate
- Fixed panic when `tvg-id` is not set.

## v2.0.1(2024-05-24)

- m3u playlists are not saved as plainfile, therefor m3u output filename is not mandatory, if given the plain m3u playlist is stored.
- Added `--healthcheck` argument for docker
- Added `catch-up`/`timeshift`  api for `xtream`

## v2.0.0(2024-05-10)

- major version change due to massive changes
- `update_on_boot` for config, default is false, if true an update is run on start
- `category_id` filter added to xtream api
- Handling for m3u files without id and group information
- Added `panel_api.php`  endpoint for xtream
- Case insensitive filter syntax
- Xtream category_id fixes, to avoid category_id change when title not changes.
- Target options `xtream_skip_live_direct_source` and `xtream_skip_video_direct_source` are now default true
- added new target option
  - `xtream_skip_series_direct_source` default is true
- Added new options to input configuration. `xtream_skip_live`, `xtream_skip_vod`, `xtream_skip_series`
- Updated docker files, New Dockerfile with builder to build an image without installing rust or node environments.
- Generating xtream stream urls from m3u input.
- Reverse proxy implementation for m3u playlist.
- Mapper can now set `epg_channel_id`.
- Added environment variables for User Credentials `username`, `password` and `token` in format `${env:<EnvVarName>}` where `<EnvVarName>` should be
  replaced.
- Added `web_ui_enabled` to `config.yml`. Default is `true`. Set to `false` to disable webui.
- Added `web_auth` to `config.yml` struct for web-ui-authentication is optional.
  - `enabled`: default true
  - `issuer` issuer for jwt token
  - `secret` secret for jwt token
  - `userfile` optional userfile with generated userfile in format "username: password" per file, default name is user.txt in config path
- Password generation argument --genpwd  to generate passwords for userfile.
- Added env var `TULIPROX_LOG` for log level
- Log Level has now module support like `tuliprox::util=error,tuliprox::filter=debug,tuliprox=debug`
- Multiple Xtream Sources merging into one target is now supported

## v1.1.8(2024-03-06)

- Fixed WebUI Option-Select
- WebUI: added gallery view as second view for playlist
- Breaking change config path. The config path is now default ./config.
  You can provide a config path with the "-p" argument.

## v1.1.7(2024-01-30)

- Renamed api-proxy.yml server info field `ip` to `host`
- Multiple server-config for xtream api. In api-proxy.yml assign server config to user

## v1.1.6(2024-01-17)

- Watch filter are now regular expressions
- Fixed watch file not created problem
- UI responds immediately to update request

## v1.1.5(2024-01-11)

- Changed api-proxy user default proxy type from `reverse` to `redirect`
- Added `xtream_resolve_series` and `xtream_resolve_series_delay` option for `m3u` target
- Messaging calling rest endpoint added
- Messaging added 'Watch' option as OptIn

## v1.1.4(2023-12-06)

- Breaking change, `config.yml` split into `config.yml` and `source.yml`
- Added `backup_dir` property to `config.yml` to store backups of changed config files.
- Added regexp search in Web-UI
- Added config Web-UI
- Added xtream vod_info and series_info, stream seek.
- Added input options with attribute xtream_info_cache to cache get_vod_info and get_series_info on disc
- for xtream api added proxy types reverse and redirect to user credentials.

## v1.1.3(2023-11-08)

- added new target options
  - `xtream_skip_live_direct_source`
  - `xtream_skip_video_direct_source`
- internal optimization/refactoring to avoid string cloning.
- new options for downloading media files from web-ui
  - `organize_into_directories`
  - `episode_pattern`
- Web-UI - Download View with multi download support
- Added WebSearch Url `web_search: '<\1> under video configuration.

## v1.1.2(2023-11-03)

- Fixed epg for xtream
- Fixed some Web-UI Problems
- Added some convenience endpoints to rest api

## v1.1.1(2023-10-31)

- Added scheduler to update lists in server mode.
- Added Xtream Cluster Live, Video, Series. M3u Playlist cluster guessing through video file endings.
- Added api-proxy config for xtream proxy, to define server info and user credentials
- Added Xtream Api Endpoints.
- Added M3u Api Endpoints.
- Added multiple input support
- Added Messaging with opt in message types [info, error, stats]
- Added Telegram message support
- Added Target watch for groups
- Fixed TLS problem with docker scratch
- Added simple stats
- Target Output is now a list of multiple output formats, !breaking change!
- RegExp captures can now be used in mapper attributes
- Added file download to a defined directory in config
- Refactored web-ui
- Added XMLTV support

Changes in `config.yml`

```yaml
messaging:
  notify_on:
    - error
    - info
    - stats
  telegram:
    bot_token: '<your telegram bot token>'
    chat_ids:
      - <your telegram chat_id>
schedules:
  - schedule: '0  0  0,8,18  *  *  *  *'
```

`api-proxy.yml`

```yaml
server:
  protocol: http
  ip: 192.168.9.3
  http_port: 80
  https_port:
  rtmp_port:
  timezone: Europe/Paris
  message: Welcome to tuliprox
user:
  - target: pl1
    credentials:
      - {username: x3452, password: ztrhgrGZrt83hjerter}

```

## v1.0.1(2023-09-07)

- Refactored sorting. Sorting channels inside group now possible

## v1.0.0(2023-04-27)

- Added target argument for command line. `tuliprox -t <target_name> -t <target_name>`. Target names should be provided in the config.
- Added filter to mapper definition.
- Refactored filter parsing.
- Fixed sort after mapping group names.
- Refactored mapping, fixed reading unmodified initial values in mapping loop from ValueProvider, because of cloned channel

## v0.9.9(2023-03-20)

- Added optional 'enabled' property to input and target. Default is true.
- Fixed template dependency replacement.
- Added optional 'name' property to target. Default is 'default'.
- Added Dockerfile
- Added xtream support
- Breaking changes: config changes for input

## v0.9.8(2023-02-25)

- Added new fields to mapping attributes and assignments
  - "name"
  - "title"
  - "group"
  - "id"
  - "chno"
  - "logo"
  - "logo_small"
  - "parent_code"
  - "audio_track"
  - "time_shift"
  - "rec"
  - "source"
- Added static suffix and prefix at inpupt source level

## v0.9.7(2023-02-15)

- Breaking changes, mappings.yml refactored
- Added `threads` property to config, which executes different sources in threads.
- WebUI: Added clipboard collector on left side
- Added templates to config to use in filters
- Added nested templates, templates can have references to other templates with `!name!`.
- Renamed Enum Constants
  - M3u -> m3u,
  - Strm -> strm
  - FRM -> frm
  - FMR -> fmr
  - RFM -> rfm
  - RMF -> rmf
  - MFR -> mfr
  - MRF -> mrf
  - Group -> group   (Not in filter regular expressions)
  - Name -> name  (Not in filter regular expressions)
  - Title -> title  (Not in filter regular expressions)
  - Url -> url  (Not in filter regular expressions)
  - Discard -> discard
  - Include -> include
  - Asc -> asc
  - Desc -> desc

## v0.9.6(2023-01-14)

- Renamed `mappings.templates` attribute `key` to `name`
- `mappings.tag` is now a struct
  - captures: List of captured variable names like `quality`.
  - concat: if you have more than one captures defined this is the join string between them
  - suffix: suffix for thge tag
  - prefix: prefix for the tag

## v0.9.5(2023-01-13)

- Upgraded libraries, fixed serde_yaml v.0.8 empty string bug.
- Added Processing Pipe to target for filter, map and rename. Values are:
  - FRM
  - FMR
  - RFM
  - RMF
  - MFR
  - MRF
    default is FMR
- Added mapping parameter `match_as_ascii`. Default is `false`.
  If `true` before regexp matching the matching text will be converted to ascii.
[unidecode](https://chowdhurya.github.io/rust-unidecode/unidecode/index.html)

Added regexp templates to mapper:

```yaml

mappings:
  - id: France
    tag: ""
    match_as_ascii: true
    templates:
      - key: delimiter
        value: '[\s_-]*'
      - key: quality
        value: '(?i)(?P<quality>HD|LQ|4K|UHD)?'
    mapper:
      - tvg_name: TF1 $quality
        # https://regex101.com/r/UV233E/1
        tvg_names:
          - '^\s*(FR)?[: |]?TF1!delimiter!!quality!\s*$'
        tvg_id: TF1.fr
        tvg_chno: "1"
        tvg_logo: https://emojipedia-us.s3.amazonaws.com/source/skype/289/shrimp_1f990.png
        group_title:
          - FR
          - TNT
```

- `mapping` attribute for target is now a list. You can assign multiple mapper to a target.

```text
mapping:
  - France
  - Belgium
  - Germany
```

## v0.9.4(2023-01-12)

- Added mappings. Mappings are defined in a file named ```mapping.yml``` or can be given by command line option ```-m```.
  ```target``` has now an optional field ```mapping``` which has the id of the mapping configuration.

- rename is now optional

## v0.9.3(2022-04-21)

- ```Strm``` output has an additional option ```kodi_style```. This option tries to guess the year, season and episode for kodi style names.
  <https://kodi.wiki/view/Naming_video_files/TV_shows>

## v0.9.2(2022-04-05)

- ```Strm``` output has an additional option ```cleanup```. This deletes the old directory given at ```filename```.

## v0.9.1(2022-04-05)

- There are two types of targets ```m3u``` and ```strm```. This can be set by the ```output``` attribute to ```Strm``` or ```M3u```.
  If the attribute is not specified ```M3u``` is created by default. ```Strm``` output has an additional option
  ```underscore_whitespace```. This replaces all whitespaces with ```_``` in the path.

## v0.9.0(2022-04-04)

- Changed filter. Filter are now defined as filter statements. Url added to filter fields.

## v0.8.0(2022-03-24)

- Changed configuration. It is now possible to handle multiple sources. Each input has its own targets.

## v0.7.0(2022-01-20)

- Updated frontend libraries
- Added Search, currently only plain text search

## v0.6.0(2021-12-29)

- Added options to target, currently only ignore_logo
- Added sorting to groups

## v0.5.0(2021-10-15)

- Fixed: config input persistence filename was ignored
- Added working_dir to configuration
- relative web_root is now checked for existence in current path and working_dir.

## v0.4.0(2021-10-08)

- Fixed server exit on playlist not found
- Added copy link to clipboard in playlist tree

## v0.3.0(2021-10-08)

- Updated frontend packages
- Added linter for code checking
- Updated tree layout and added hover coloring
- Fixed Url Field could not be edited after drop down selection
- Added download on key-"Enter" press

## v0.2.0(2021-10-07)

- Added simple WEB-UI
  - Start in server mode

## v0.1.0(2021-10-01)

- Initial project release
