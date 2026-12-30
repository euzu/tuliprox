# Matchday

`matchday` is a bundled integration plugin that turns the sports streams of your providers into
scheduled event channels. It caches the schedules of the configured leagues, matches the live streams of the
configured provider groups to those events, and returns one numbered channel per event with a pregame, event and
postgame guide. Team mode adds an EPG-only guide channel per configured team and, optionally, a managed channel that
plays the team's matched game streams.

Matchday publishes its channels through [Managed Channels](./managed-channels.md) and serves its programmes as
plugin guide data (contract `managed-channel-hooks-v1-1`, see
[Contract v1.1](./managed-channels.md#contract-v11-managed-channel-hooks-v1-1)). It asks the host for a playlist
update through `host-v1-2` when a lifecycle window opens or closes (see
[Requesting a playlist update](./host-api.md#requesting-a-playlist-update-host-v1-2)).

## What it does

- **`refresh-schedules` task**: refreshes every configured league for yesterday, today and the next `days_ahead` days
  and caches each day separately; a day that is cached and still inside its TTL is skipped. Each row in
  `data/leagues.json` names its provider (ESPN stays the default; unknown dotted codes route to ESPN soccer). For ESPN
  leagues, the task fetches the scoreboard per day. For `cricket-test`, `cricket-odi` and `cricket-t20i` (men's
  internationals), it fetches ESPN's list of cricket tours per day, then the scoreboard of every tour that plays the
  class. For OpenLigaDB leagues (`https://api.openligadb.de`, no API key),
  it sends one season request (`getmatchdata/<shortcut>/<season>`) per league per run, only when a window day or a
  configured team's schedule is stale (season = start year, July or later -> that year; up to two requests when the
  window crosses July 1). The same run caches the team list of every league named by a `teams` entry (from
  `getavailableteams` for OpenLigaDB) and the schedule of every configured team (OpenLigaDB team schedules come from the
  season payload, with no extra request, and an unfinished match 3 hours past kickoff counts as final).
  For Jolpica-F1 (`f1-jolpica`, `https://api.jolpi.ca/ergast/f1`, Ergast-compatible, no API key), it fetches the season
  calendar (`<season>/races.json`) once per needed season when a window day is stale and requests qualifying, sprint,
  race results or driver-standings rosters only for races overlapping stale window days.
  For TheSportsDB (`super-league`, `rfl-championship`, `https://www.thesportsdb.com/api/v1/json`), it fetches
  `eventsday.php` once per stale window day, completes capped days (3 or more events) and forward team schedules
  (`team_schedule_days_ahead`, up to 8 rounds per run) via `eventsround.php`, and for configured team channels fetches
  `search_all_teams.php` once per league merged with cached event teams (the default free key `123` caps
  `eventsday.php` at 3 events and lists at 10; a premium `thesportsdb_api_key` avoids the caps).
  Team stats and records run for ESPN leagues only and are not available for OpenLigaDB, Jolpica-F1 or TheSportsDB leagues.
  After the schedules, the run refreshes the standings table of every ESPN league the player answer reads (one request
  per league per hour; a league without a table caches the empty answer). When the set of
  events whose create window opened or whose delete time passed — or a configured team's game window — changed since
  the last run, the task asks the host for a playlist update. `busy` and `rate-limited` are normal answers and never
  fail the run.
- **Provider backoff**: an HTTP 429 or 403 from a provider is not retried. A 429 on any provider, 403 answers from
  three different leagues in a row on ESPN, or a single 403 on OpenLigaDB, Jolpica-F1 or TheSportsDB starts one wait
  for every request to that provider (on ESPN the limit is per IP, where a single league that answers 403 is only a
  failed day; OpenLigaDB, Jolpica-F1 and TheSportsDB each share one host without per-league access rules). The wait is
  the `Retry-After` value, kept between 60 s and 6 h, or without that header 300 s, doubled for each repeat up to 6 h.
  ESPN stores its wait in KV key `espn:backoff`, OpenLigaDB in `openligadb:backoff`, Jolpica-F1 in `jolpica:backoff`
  and TheSportsDB in `thesportsdb:backoff`, so the wait outlasts the run and a restart, and a wait of one provider
  never stops another. While a provider's wait runs, the task fetches nothing from it, keeps the cached days and
  reports `espn backoff until <time>`, `openligadb backoff until <time>`, `jolpica backoff until <time>` or
  `thesportsdb backoff until <time>`; a successful answer resets the doubling. Timeouts and 5xx answers are still
  tried up to three times.
- **`playlist.loaded` hook** (`source-hooks-v1-1`): for the inputs named in `sources`, snapshots the live channels of
  the configured groups, matches them against the cached events, and stores the inventory and the match results in
  KV. The host calls the hook once per batch of `plugins.batch_size` channels; the plugin merges the batches of one
  load into one inventory (at most 20,000 streams) and removes the streams the load no longer contains when its
  last batch is done. Inventory scanning is bounded to 1 s of whole host-clock seconds (up to one second more) and
  matching to 4,000 streams and 3 s from hook entry, leaving the rest of the 5 s hook deadline for KV writes.
  It never changes the playlist, so it runs in the background (`resources.playlist_loaded: background`): the
  playlist update does not wait for it, and the managed channels of an update use the match results of the
  previous load. When a completed pass changes which stream feeds which event, and `auto_update` is on, the plugin
  queues one more playlist update that builds from the stored playlists (`stored_inputs`), so no provider is asked
  again, whatever the input's `cache_duration`. That update finds the same matches and queues nothing more.
- **`playlist.managed-channels` hook** (`managed-channel-hooks-v1-1`): plans the channels with the lifecycle rules at
  the host clock, assigns numbers, renders names, groups and logos through the templates, renders the event programme
  and the pregame/postgame filler, and returns the channels and programmes. The plan is stored per binding, which is
  what keeps numbers sticky and keeps a live channel alive when its stream disappears. A stream that is still listed under another name is let go
  unless it matches the event again: providers reuse a slot, with the same stream id, for the next event.
- **Team channels**: one guide channel per configured team with its schedule and filler. A team entry with
  `mode: managed` additionally returns a channel that carries the team's matched game streams inside the game window.
- **Every stream of an event** either folds into one channel (`fallback_streams: best_only`, the default) or becomes a
  member of one failover group (`fallback_streams: failover`).

## Requirements

- tuliprox **3.4.47 or newer**. The manifest sets `min_tuliprox_version: 3.4.47`; an older host marks the plugin
  invalid with ``it needs tuliprox 3.4.47 or newer, this is <version>``.
- The host contract `managed-channel-hooks-v1-1`, the host imports `host-v1-2` and `host-v1-4`, and plugin SDK 1.1.0.
- Outbound HTTPS to the ESPN site API (`https://site.api.espn.com/apis/site/v2/sports`, or `espn_base_url`), the
  OpenLigaDB REST API (`https://api.openligadb.de`, or `openligadb_base_url`, no API key), the Jolpica-F1 API
  (`https://api.jolpi.ca/ergast/f1`, or `jolpica_base_url`, no API key) and the TheSportsDB API
  (`https://www.thesportsdb.com/api/v1/json`, or `thesportsdb_base_url`), configurable for a proxy or a test server.
- Only live streams are managed: live, live-unknown, HLS and DASH in the live cluster.
- Capabilities: `network` (ESPN, OpenLigaDB, Jolpica-F1 and TheSportsDB), `storage` (KV state), `playlist_write` (managed channels and the
  update request) and `image_cache` (logos served from this server's resource cache).

## Install

**Bundled.** The container image ships Matchday under `/app/plugins`, which the host searches before the configured
plugins directory. An installed package without an approval shows as **pending approval**: open the plugin, review it
and approve it, then enable it. Approval has to name every capability the package asks for (`network`, `storage`,
`playlist_write`, `image_cache`). A `plugins.plugins[]` entry in `config.yml` is an approval of its own.

**Marketplace.** If your marketplace source lists `matchday`, install it on the Marketplace page, review the
capabilities, approve and enable. See [Plugin Marketplace](./marketplace.md). Otherwise install the `.tlpx` from the
plugin's release with **Plugins → Install plugin**, or with `POST /api/v1/plugins` as described in
[Packaging](./packaging.md#installing) and [Quickstart](./quickstart.md).

**Build it yourself.**

```sh
make plugin-integrations   # target/plugin-matchday/matchday.tlpx
make plugins               # all bundled plugins, staged into target/staged-plugins/<id>/
```

The build needs the `wasm32-wasip2` target (`rustup target add wasm32-wasip2`).

## Setup

### 1. Bind the plugin to an input or target

Without a binding matchday still matches events, but its channels reach no playlist, and the follow-up update
after a background run is rejected. In the web UI open **Sources**, edit the input or target and add matchday under
**Managed channels**. The editor offers matchday only after the plugin is approved and enabled (see
[First run](#5-first-run)), so do that first when you bind it in the web UI. In `source.yml` the same setting is the
`managed_channels` key.

A managed-channel binding is a list entry on the target (or on the input). A target binding with
`stage: after_filter` adds the channels after the target's processing filter, so they bypass it; only this target
receives them. Persist/output filters and bouquet restrictions still apply. See
[Managed Channels](./managed-channels.md#select-the-destination) for the three insertion points.

```yaml
inputs:
  - name: provider
    type: m3u
    url: https://provider.example/playlist.m3u

sources:
  - inputs: [provider]
    targets:
      - name: Main TV
        mapping: [matchday-team-guides]
        managed_channels:
          - plugin: "plugin:matchday"
            stage: after_filter
        options:
          failover_groups:
            enabled: true
        output:
          - type: xtream
```

`options.failover_groups.enabled` is what lets `fallback_streams: failover` collapse an event's streams into one
channel; without it every matched stream becomes its own channel. The `mapping` entry is only needed for team guide
channels that a provider channel has to reference (see [Team mode](#3-team-mode)) and refers to a mapping in
`mapping.yml`.

The target must include an output that keeps an EPG database, an `xtream` or an `m3u` output; its users then fetch
the guide from the target's `/xmltv.php` endpoint. `strm`, HDHomeRun and plugin outputs carry no EPG, so a target with
only those publishes no guide.

### 2. Configure the plugin

Settings are written to `config.yml` under `plugins.plugins[].settings`, or edited in the plugin's settings form in the
Web UI. A source names the tuliprox input and the provider groups to scan; `leagues` decides which competitions (from
the built-in league table, or dotted ESPN soccer slugs) the events may belong to.

```yaml
plugins:
  plugins:
    - id: matchday
      enabled: true
      settings:
        leagues: [nfl, nba, eng.1]
        days_ahead: 3
        timezone: Europe/Berlin
        sources:
          - input: provider
            groups: ["(?i)live sport|sport"]
            leagues: [nfl, eng.1]
        lifecycle:
          create: before_event
          delete: after_event
          pre_buffer_minutes: 60
          post_buffer_minutes: 60
        numbering:
          range_start: 101
          stability: compact
          order: sport_league
        channel_group: "{sport} | {league}"
        fallback_streams: failover
        auto_update: true
```

The settings above produce numbered channels in groups such as `Football | NFL`, created 60 minutes before kickoff
and kept 60 minutes past the estimated end. `groups` holds regular expressions over provider group names; an empty
list scans every group of the input. `include` and `exclude` narrow the scan by stream name.

#### Games on normal channels

A channel such as `ESPN 2` never names a game, but its guide does. List such channels under `linear`, and the game's
event channel gets them as one more stream:

```yaml
sources:
  - input: provider_a
    groups: ["^US Sports Events"]
    linear: ["^ESPN", "^FOX Sports 1$", "^TNT$"]
```

- Matchday compares the title and the subtitle of the programmes with the cached games by the same rules as stream names:
  a game needs its teams, a race or a fight night its event name. The programme must begin between 60 minutes before and
  30 minutes after the start.
- Repeats are left out: programmes marked as previously shown, and titles with words such as "replay" or "highlights".
- `groups`, `include` and `exclude` do not apply to `linear` channels. The channel needs a guide id from the
  provider; without one it is treated like any other stream.
- The titles come from the guide that the previous update stored for the target, so a new guide counts one update later.
- It works for bindings on a target. An input has no stored guide.
- Streams that name the game come first, unless an `ordering` rule says otherwise. With `fallback_streams: best_only` a
  normal channel is therefore used only when no other stream shows the game. While a game is live, the stream it began
  with stays first; set `ordering.pin_top_stream_while_live: false` when a better stream should take over at once.

### 3. Team mode

A `teams` entry names a league and a team. The team is the provider team id or any name the cached team list resolves
(display name, short name, abbreviation or location). Matchday publishes an EPG-only guide channel with a stable id,
`DetroitLions.nfl` by default.

```yaml
plugins:
  plugins:
    - id: matchday
      settings:
        leagues: [nfl]
        teams:
          - league: nfl
            team: Detroit Lions
          - league: nfl
            team: "8"
            channel_id: lions-hd
            mode: managed
            lifecycle: game_days
        channel_id_format: "{team_name|pascal}.{league_id}"
        team_schedule_days_ahead: 30
```

- **Guide channel**: EPG-only. Its programmes are the team's games of the next 14 days with a 6-hour lookback, plus
  filler. It appears in the target's XMLTV only when a channel of the final target playlist references its id; an
  unreferenced guide channel is pruned by the host.
- **Managed channel** (`mode: managed`): while the team has a game inside its lifecycle window and the matcher found a
  stream for it, Matchday returns a managed channel whose EPG id is the guide id and whose URL is the best matched
  stream of that game. Outside the window no channel is invented; the reason is reported (`no game in its lifecycle
  window`, `in season, but no game window is open`, `off-season`, `the game has no matched stream`).
- **`lifecycle`**: `persistent` (wanted every day), `in_season` (wanted while a game starts inside the team schedule
  lookahead), `game_days` (wanted only while a game sits inside its event-channel lifecycle window). A tuliprox
  managed channel needs a URL, so all three shapes publish the managed channel only while a game window is open and a
  stream is matched.

**Reference the guide id from a provider channel.** If your provider playlist already carries the guide id in its
`tvg-id`, nothing else is needed. Otherwise map the provider channel's EPG id to the guide id and attach the mapping to
the target (the `mapping: [matchday-team-guides]` entry in the `source.yml` example). The mapping lives in
`mapping.yml`:

```yaml
mappings:
  mapping:
    - id: matchday-team-guides
      mapper:
        - filter: 'Name ~ "(?i)lions"'
          script: |
            @epg_channel_id = "DetroitLions.nfl"
```

Narrow the filter when several provider channels contain the word. Matching is case-insensitive, so the guide id and
the `tvg-id` need not share a case. See [Mapping DSL](../configuration/mapping-dsl.md) for the writable
`@epg_channel_id` field.

### 4. Schedule `refresh-schedules`

The manifest suggests `0 */30 * * * *` (seconds first: every 30 minutes) and clamps the task to 10 minutes. A
`default_schedule` is only a suggestion — nothing runs until the admin adds a schedule entry:

```yaml
schedules:
  - schedule: "0 */30 * * * *"
    type: plugin_task
    plugin: matchday
    task: refresh-schedules
```

After the schedules, a run also refreshes the standings table of every ESPN league the player answer reads that has
team endpoints: one request per league per hour, a league without a table caches the empty answer for that hour, and
a failed request keeps the cached table. `concurrency: skip` drops a new run while one is still going. In the Web UI, you can schedule the task under
**Config -> Schedules** (**Plugin task** -> `matchday` / `refresh-schedules`) and run it immediately on **Plugins -> Tasks ->
Run now**. Over HTTP, a manual run is `POST /api/v1/plugins/matchday/tasks/refresh-schedules/run` and the plugin's
task list is `GET /api/v1/plugins/matchday/tasks`. Run it after changing leagues, because the cached schedules of a new
league are empty until the next run. See [Schedules](../configuration/config.md#4-schedules-schedules).

### 5. First run

Approve and enable the plugin, then trigger a playlist update (or wait for the next scheduled one). On the first run
the task fetches the schedules, `playlist.loaded` snapshots and matches the streams, and the reconcile hook returns the
channels. The Matchday page shows the match report and the planned channels; `get-channels` and `get-match-report`
return the same data over RPC.

## Settings reference

Defaults are those of `config-schema.json`. Unknown or mistyped values are logged and replaced by their default; a bad
configuration never aborts the instance.

| Key | Default | Meaning |
| --- | --- | --- |
| `leagues` | `[]` | League codes to track (`nfl`, `nba`, `eng.1`, `ger.3`, `ger.w.1`, `f1-jolpica`, `super-league`, `rfl-championship`) from the built-in table, or dotted ESPN soccer slugs. Empty tracks nothing. At most 40. |
| `days_ahead` | `3` | Days of schedules after today, 1 to 14. |
| `timezone` | `UTC` | IANA timezone name (`Europe/Berlin`) or a whole-hour offset (`UTC+1`, `GMT-5`, `+02:00`). It decides which calendar day an event belongs to. Offsets have no daylight saving time; prefer the IANA name. |
| `espn_base_url` | `https://site.api.espn.com/apis/site/v2/sports` | ESPN site API base URL, for a proxy or a test server. |
| `openligadb_base_url` | `https://api.openligadb.de` | OpenLigaDB REST API base URL, for a proxy or a test server. |
| `jolpica_base_url` | `https://api.jolpi.ca/ergast/f1` | Jolpica-F1 Ergast-compatible API base URL, for a proxy or a test server. |
| `thesportsdb_base_url` | `https://www.thesportsdb.com/api/v1/json` | TheSportsDB JSON API base URL (without the API key segment), for a proxy or a test server. |
| `thesportsdb_api_key` | `123` (when blank) | TheSportsDB API key (write-only credential, redacted from logs). Blank uses the free key `123` (caps `eventsday.php` at 3 events and lists at 10); a premium key avoids the caps. |
| `sources` | `[]` | Inputs to scan, see below. |
| `teams` | `[]` | Team channels, see below. At most 200. |
| `team_schedule_days_ahead` | `30` | Days of team schedules to fetch, 1 to 365. |
| `channel_id_format` | `{team_name\|pascal}.{league_id}` | Id template of a team channel. Tokens: `{team_name\|pascal}`, `{team_name_pascal}`, `{team_name}`, `{team_abbrev}`, `{provider_team_id}`, `{league_id}`, `{league}`, `{sport}`. |
| `cache_logos` | `true` | Serve every emitted logo through the host image cache. A failed fetch keeps the upstream URL. |
| `channel_group` | `{sport} \| {league}` | The group pattern. Tokens: `{sport}`, `{league}`, `{league_id}`, `{league_abbrev}`, `{exception_keyword}`. |
| `fallback_streams` | `best_only` | `best_only` keeps the best stream of an event; `failover` returns every stream as a failover-group member. |
| `lifecycle` | see below | Create/delete timing, buffers, durations and duplicate handling. |
| `numbering` | see below | Channel numbers: range, stability, order, pins. |
| `templates` | built-in starters | Custom templates, assignments and render preferences. |
| `filler` | all on | Pregame, postgame and idle filler switches and minute caps. |
| `auto_update` | `true` | Ask the host for a playlist update when a lifecycle window opens or closes. |

### `sources[]`

| Field | Default | Meaning |
| --- | --- | --- |
| `input` | required | The tuliprox input name. |
| `groups` | `[]` | Regular expressions over provider group names. Empty scans every group of the input. |
| `include` | `[]` | Regular expressions over stream names; a stream must match one. Empty keeps every stream. |
| `exclude` | `[]` | Regular expressions over stream names; a matching stream is skipped. |
| `linear` | `[]` | Regular expressions over the names of normal channels whose guide titles are searched for games. |
| `leagues` | `[]` | Leagues this source matches against; empty uses the global `leagues`. |
| `teams` | `""` | Regex extracting the two sides, with named groups `team1` and `team2`. |
| `date`, `month`, `day`, `time`, `league`, `fighters`, `event_name`, `feed_team` | `""` | Custom extraction regexes for stream names the built-in patterns do not cover. |

### `lifecycle`

| Field | Default | Meaning |
| --- | --- | --- |
| `create` | `same_day` | `same_day` opens at the first instant of the event's local day; `before_event` opens a buffer before kickoff. |
| `delete` | `same_day` | `same_day` keeps a channel to the end of the event's local day; `after_event` deletes a buffer after the estimated end. |
| `pre_buffer_minutes` | `60` | Create buffer in `before_event` timing, 0 to 20160. |
| `post_buffer_minutes` | `60` | Delete buffer in `after_event` timing, 0 to 20160. |
| `default_duration_hours` | `3.0` | Event length when the sport table and the template have no answer, greater than 0. |
| `sport_durations` | `{}` | Sport code to usual event length in hours, overriding the built-in table. |
| `include_final_events` | `false` | Keep channels of events whose status is already final. |
| `create_postponed` | `true` | Give postponed events a channel too. |
| `league_overrides` | `{}` | League code to `{create, pre_buffer_minutes}`. |
| `duplicate_mode` | `consolidate` | `consolidate` merges every stream of an event into one channel, `separate` gives each stream its own, `ignore` keeps the first. |
| `keywords` | `[]` | Exception keywords that override the consolidation mode per stream. A row has `label` (required), `terms`, `stream_pattern`, `group_pattern`, `group_names`, `stream_keys`, `behavior`, `sort_order`, `enabled`. |
| `race_feed_keywords` | `{}` | League code to its own keyword rows, added before the global ones. |
| `feed_separation` | `{enabled: false, sports: [], label_style: team_name, unlabeled: separate, home_terms: [], away_terms: []}` | Put home and away feeds of one event on their own channels. The channel name gets `(<label>)` appended per `label_style` unless the template already uses a feed variable. `home_terms` and `away_terms` add whole terms that name a feed. |
| `ordering` | `{rules: [], pin_top_stream_while_live: true}` | Which stream of a channel plays first. |
| `untagged_keyword_label` | `null` | The `{exception_keyword}` value of a channel no keyword matched. |
| `timezone` | `""` | Empty follows the plugin `timezone`. |

#### Feed badges

A stream names its feed with a badge. Detection runs in this order: configured
`home_terms`/`away_terms` and built-in Home/Away badges, then a custom
`feed_team` regex on `sources[]` (named group `feed_team` or group 1), then an
automatic team-name check: text outside the matchup (`A vs B`) that names
exactly one event team names that side's feed, for example
`Rockets vs Thunder (Rockets In-Arena)` for the Rockets feed. Naming both
teams or neither keeps the side unknown. Matchday strips the badge before it reads the teams, so the badge never
pollutes a team name. A badge is one of:

- `home` or `away` followed by `feed`, `team feed`, `broadcast`, `call`, `commentary` or `stream`, anywhere in the
  name. For away, `visitor`, `visiting` or `road` count instead of `away` (`Visitor Feed`, `Road Commentary`).
- `home` or `away` alone in round or square brackets, such as `(Home)` or `[AWAY]`.
- `home` or `away` alone at the very start or the very end of the name, set off by a separator such as `-`, `|`,
  `:` or `/`.

A plain word inside the name is not a badge: `Home Run Derby`, `Home Nations` and `Away Days` stay untouched. For
example, `NHL 01: Bruins @ Rangers (Home)` is the home feed of that game, and `MLB | Yankees vs Red Sox - Away Feed`
is its away feed. `home_terms` and `away_terms` add whole terms of your own, matched before the built-in patterns;
add them when your provider marks its feeds differently, for example `home_terms: ["HomeOf"]` for a name that ends
in `(HomeOf)`. Detection also runs while `feed_separation` is disabled, so the `home_feed` and `away_feed` ordering
rules can still prefer a feed; with separation disabled, channels, ids and names are unchanged. A stream without a
badge follows `unlabeled`.

### `numbering`

| Field | Default | Meaning |
| --- | --- | --- |
| `range_start` | `101` | The first number of the default lane, at least 1. |
| `range_end` | `null` | The last number of the default lane; null leaves it open. |
| `stability` | `compact` | `compact` renumbers by priority every run; `gap` and `strict` keep held numbers. |
| `gap_size` | `3` | Spacing between channels in gap mode, at least 1. |
| `order` | `sport_league` | What leads the number order: `sport_league` or `start_time`. |
| `sport_order` | `{}` | Sport code to its sort priority (lower first). |
| `league_order` | `{}` | `sport\|league` to its sort priority, or a list of `{sport, league, priority}`. |
| `priority_teams` | `[]` | Teams whose channels float ahead of their scope; a row is `{sport, team_name, scope}`. |
| `pins` | `[]` | Pinned numbering lanes for a team, league or sport; a row needs `sport` and `start`. |
| `reset_enabled` | `true` | Re-grid every channel once a day. |
| `reset_time_minutes` | `240` | Minutes after local midnight the daily re-layout may run, 0 to 1439. |
| `timezone` | `""` | Empty follows the plugin `timezone`. |

### `templates` and `filler`

| Field | Default | Meaning |
| --- | --- | --- |
| `templates.items` | `[]` | Custom templates; a row replaces a built-in template of the same name. |
| `templates.assignments` | `[]` | Assignment rules, most specific first; a row is `{template, sports?, leagues?}`. |
| `templates.fallback` | `Default Event (Starter)` | The template an unassigned event uses. |
| `templates.time_format_24h` | `false` | Render times in 24-hour form. |
| `templates.show_timezone` | `true` | Show the timezone in rendered times. |
| `templates.matchup_order` | `auto` | `auto`, `home_first` or `away_first`. |
| `templates.art_base_url` | `""` | Base URL prefix for the relative logo and artwork paths (`game-thumbs` layout) used by the built-in starter templates; empty omits relative programme and filler artwork while event channels fall back to provider team or league logos and team channels fall back to provider team logos. |
| `filler.pregame` | `true` | Render pregame filler. |
| `filler.postgame` | `true` | Render postgame filler. |
| `filler.idle` | `true` | Render idle filler; team channels use it, event channels do not. |
| `filler.pregame_minutes` | `0` | How much of the create-to-kickoff window to fill; 0 fills all of it. |
| `filler.postgame_minutes` | `0` | How much of the end-to-delete window to fill; 0 fills all of it. |

#### Artwork base URL (`templates.art_base_url`)

The built-in starter templates use relative `game-thumbs`-compatible paths
(`{league_code}/{away_team|pascal}/{home_team|pascal}/logo.png?...`,
`{league_id}/.../cover.png?...`). The default `templates.art_base_url: ""` avoids
depending on a third-party service and never emits host-less relative URLs:
event channels fall back to provider team or league logos (feed team, home team,
away team, then league), team channels fall back only to their provider team logo
(and team game programmes fall back to the channel logo, then the home team
logo), and relative event programme icons and event/team filler artwork are
omitted. Set `art_base_url` to a self-hosted `game-thumbs` server to resolve the
starter paths:

```yaml
templates:
  art_base_url: "https://art.example.com"
```

Relative starter paths then resolve to `<art_base_url>/<path>`, while absolute
`http://` and `https://` URLs in custom templates are exempt from base-URL
prefixing (they still undergo normal template variable resolution). A
`game-thumbs`-compatible server may not cover every Matchday league (for example
international cricket tours `cricket-test`, `cricket-odi`, `cricket-t20i`); leaving
`art_base_url` empty or using custom absolute URLs handles those cleanly.

#### Custom template example

A template row is a settings object with a `name` and the fields to change; every other field
defaults to empty, except `game_duration_mode` (defaults to `sport`) and
`xmltv_video.quality` (defaults to `HDTV`). A row whose `name` matches a built-in starter replaces that starter. The
built-in starters are `Default Team (Starter)`, `Soccer Team (Starter)`, `College Team (Starter)`,
`Default Event (Starter)`, `College Event (Starter)`, `Soccer Club Event (Starter)`,
`Combat Event (Starter)`, `International Event (Starter)`, `Tennis Event (Starter)` and
`Racing Event (Starter)`. They are compiled into the plugin; copy a starter's fields from
[`plugins/integrations/matchday/data/templates/defaults.json`](https://github.com/euzu/tuliprox/blob/develop/plugins/integrations/matchday/data/templates/defaults.json)
in the tuliprox repository and change the formats you care about:

```yaml
templates:
  # Relative art paths are prefixed with this base; absolute URLs stay unchanged.
  art_base_url: "https://art.example.com"
  items:
    - name: "My Event"
      template_type: event
      event_channel_name: "{league}: {team1} {at_vs} {team2}"
      title_format: "{gracenote_category}"
      subtitle_template: "{team1} {at_vs} {team2}"
      program_art_url: "{league_id}/{away_team|pascal}/{home_team|pascal}/cover.png?style=6&logo=true&fallback=true"
      pregame_enabled: true
      postgame_enabled: true
      pregame_fallback:
        title: "Coming up: {gracenote_category} at {game_time}"
        subtitle: "{team1} {at_vs} {team2}"
        description: "{game_preview}"
      postgame_fallback:
        title: "{gracenote_category}: Final"
        subtitle: "{team1} {at_vs} {team2}"
        description: "{event_result_text}"
  assignments:
    - template: "My Event"
      leagues: ["nba"]
```

Formats use `{variable}` placeholders and `{variable|filter}` with the filters `urlencode`, `url`,
`lower`, `upper`, `title`, `pascal` and `slug`. The variables a format can use depend on the
template kind. Event templates commonly use `{team1}` and `{team2}` (the two teams in
`templates.matchup_order`), `{at_vs}` (the perspective-free connector), `{home_team}` and
`{away_team}` with their `{home_team_short}`, `{away_team_abbrev}`, `{home_team_logo}` and
`{away_team_logo}` forms, `{league}`, `{league_id}`, `{sport}`, `{venue}`, `{game_date}`,
`{game_time}`, `{today_tonight}`, `{game_preview}` and `{event_result_text}`. Team templates
instead speak from the team's point of view: `{team_name}`, `{team_abbrev}`, `{opponent}`,
`{opponent_abbrev}`, `{is_home}`, `{is_away}`, `{vs_at}` and `{home_away_text}`. With
`feed_separation` enabled, an event template renders once per feed and can name the feed with
`{feed_team}`, `{feed_team_short}`, `{feed_team_abbrev}`, `{feed_home_away}` (Home or Away),
`{broadcast_feed}` (`Home Team Feed` / `Away Team Feed`) and `{is_home_feed}` / `{is_away_feed}`.
For a match over several days (a cricket Test), `{match_day}` is the day (`Day 2`), and the date and time variables
follow that day.
An unknown variable stays literal as `{name}`, so a typo is visible; a known variable without data renders empty.

### `teams[]`

| Field | Default | Meaning |
| --- | --- | --- |
| `league` | required | The league code the team plays in (from the built-in table or a dotted ESPN soccer slug). |
| `team` | required | The provider team id, or a name, short name or abbreviation resolved against the cached team list. |
| `channel_id` | id from `channel_id_format` | The guide id. |
| `mode` | `guide` | `guide` publishes the EPG channel only; `managed` adds a channel with the team's matched game streams inside the game window. |
| `lifecycle` | `persistent` | `persistent`, `in_season` or `game_days`. |
| `template` | starter for the sport | The team template name. |

### Providers and their leagues

Each row in `data/leagues.json` names its provider; ESPN (`espn`) stays the default, and unknown dotted codes route
to ESPN soccer. OpenLigaDB (`openligadb`, `https://api.openligadb.de`, no API key) serves two built-in leagues,
Jolpica-F1 (`jolpica`, `https://api.jolpi.ca/ergast/f1`, Ergast-compatible, no API key) serves Formula 1 with full
session calendars, qualifying grids, sprint/race classifications and pre-race driver rosters, and TheSportsDB
(`thesportsdb`, `https://www.thesportsdb.com/api/v1/json`) serves Rugby League Super League and the RFL Championship.
MLB Stats (`mlbstats`, `https://statsapi.mlb.com/api/v1`, no API key) serves the Minor League Baseball levels,
HockeyTech (`hockeytech`, `https://lscluster.hockeytech.com/feed`, public site keys) serves the ECHL and the
Canadian junior hockey leagues below, NASCAR (`nascar`, `https://cf.nascar.com/cacher`, no API key) serves the
three NASCAR series with practice, qualifying and race sessions, Squiggle (`squiggle`,
`https://api.squiggle.com.au`, no API key) serves the AFL, and Bell Media (`bellmedia`,
`https://next-gen.sports.bellmedia.ca/v2`, no API key) serves the CFL and the Canadian hockey leagues below:

| League code | League | Provider / ID |
| --- | --- | --- |
| `ger.3` | 3. Liga | `openligadb` (`bl3`) |
| `ger.w.1` | Frauen-Bundesliga | `openligadb` (`ffb1`) |
| `f1-jolpica` | Formula 1 (Jolpica) | `jolpica` (`f1`) |
| `super-league` | Super League | `thesportsdb` (`4415`, `English Rugby League Super League`) |
| `rfl-championship` | RFL Championship | `thesportsdb` (`4589`, `English RFL Championship`) |
| `echl` | East Coast Hockey League | `hockeytech` (`echl`) |
| `ushl` | United States Hockey League | `hockeytech` (`ushl`) |
| `ojhl` | Ontario Junior Hockey League | `hockeytech` (`ojhl`) |
| `bchl` | British Columbia Hockey League | `hockeytech` (`bchl`) |
| `sjhl` | Saskatchewan Junior Hockey League | `hockeytech` (`sjhl`) |
| `ajhl` | Alberta Junior Hockey League | `hockeytech` (`ajhl`) |
| `mjhl` | Manitoba Junior Hockey League | `hockeytech` (`mjhl`) |
| `mhl` | Maritime Junior Hockey League | `hockeytech` (`mhl`) |
| `gohl` | Greater Ontario Hockey League | `hockeytech` (`gojhl`) |
| `afl` | Australian Football League | `squiggle` (`afl`) |
| `cfl` | Canadian Football League | `bellmedia` (`cfl`) |
| `chl` | Canadian Hockey League | `bellmedia` (`chl`) |
| `ohl` | Ontario Hockey League | `bellmedia` (`ohl`) |
| `whl` | Western Hockey League | `bellmedia` (`whl`) |
| `qmjhl` | Quebec Major Junior Hockey League | `bellmedia` (`lhjmq`) |
| `ahl` | American Hockey League | `bellmedia` (`ahl`) |
| `pwhl` | Professional Women's Hockey League | `bellmedia` (`pwhl`) |
| `milb-aaa` | Triple-A | `mlbstats` (`11`) |
| `milb-aa` | Double-A | `mlbstats` (`12`) |
| `milb-high-a` | High-A | `mlbstats` (`13`) |
| `milb-a` | Single-A | `mlbstats` (`14`) |
| `rookie` | Rookie | `mlbstats` (`16`) |
| `nascar-cup` | NASCAR Cup Series | `nascar` (`1`) |
| `nascar-xfinity` | NASCAR O'Reilly Auto Parts Series | `nascar` (`2`) |
| `nascar-truck` | NASCAR Craftsman Truck Series | `nascar` (`3`) |

The default free TheSportsDB API key (`123`) caps `eventsday.php` at 3 events and lists at 10; Matchday completes
capped days and forward team schedules via `eventsround.php`, merges `search_all_teams.php` with the home and away
teams of cached events (deduplicated by team id), and configuring a premium `thesportsdb_api_key` avoids the caps.
Forward rounds start from a round seen in the window or in the stored team schedule, so a team schedule first set up in
a break week (no game in the window) fills once the next game enters the window. Team
stats and records are not available for OpenLigaDB, Jolpica-F1, TheSportsDB, MLB Stats, HockeyTech, NASCAR, Squiggle
or Bell Media leagues (the stats step runs for ESPN leagues only).
OpenLigaDB is community-maintained, and a league shortcut can change between seasons (the Frauen-Bundesliga was `fbl1`
in 2025 and is `ffb1` in 2026), so the row is updated when OpenLigaDB renames it.

## UI pages

- **Matchday** in the menu: a page with the tabs **Match report** (per input: matched streams with their event,
  unmatched streams with their reason, and counts), **Channels** (the stored plan per binding, with numbers, event,
  start, delete time and members), **Events** (the cached events for a league and date range, with the days that
  are not cached yet) and **Aliases & corrections** (team aliases and per-stream corrections). The page is built with
  the UI kit (`_sdk/ui.css` and `_sdk/ui.js`, with the web UI font) and follows the host locale; `ui/locales` holds
  `ar`, `de`, `en`, `es`, `fr`, `ru` and `tr`.
- Channel bindings are edited on the target or input itself, in its **Managed channels** section. The settings
  form in the Plugin Manager is built from `config-schema.json`, and every `title` and `description` there is a
  locale key.

## RPC and MCP tools

`POST /api/v1/plugins/matchday/rpc/<method>` with the method's JSON body. The read methods are also MCP tools when the
admin approved the plugin with MCP exposure and `mcp.plugin_tools` is enabled; their tool names are
`plugin_matchday_<method>` with `-` replaced by `_`.

| Method | Kind | MCP tool | Answer |
| --- | --- | --- | --- |
| `get-events` | read | `plugin_matchday_get_events` | Cached events for a league (`league`, null = every configured league) and a date range (`from`, `to`, `limit` up to 500). |
| `get-match-report` | read | `plugin_matchday_get_match_report` | Per input: matched streams with their event, unmatched streams with their reason, counts. `input` null reads every configured source. |
| `get-channels` | read | `plugin_matchday_get_channels` | The stored plan of one binding (`input:<name>` or `target:<name>`) or of every known binding. |
| `get-teams` | read | `plugin_matchday_get_teams` | The configured teams with their guide id, template, cached schedule and next game. |
| `list-aliases` | read | `plugin_matchday_list_aliases` | The stored team aliases. |
| `set-alias` | write | — | Add or replace a team alias (`alias`, `team_name`, optional `league`). |
| `delete-alias` | write | — | Remove a team alias. |
| `set-correction` | write | — | Pin the stream `stream_key` of `input` to an event id, or to `ignore` (both fields required; `input` is matched case-insensitively). |
| `delete-correction` | write | — | Remove the correction of `stream_key` of `input`. |

`get-player-events`, `get-player-standings` and `get-player-team-season` are not on this route and not MCP tools:
they are the player-audience methods, see [Player API](#player-api-get-player-events) below.

## Player API (`get-player-events`)

`get-player-events` is the plugin's player-audience read. It returns the cached events of a date range and, per event,
the channels of the **caller's own playlist** that show it. A player client calls it with a player token and plays the
channels it gets back through its normal stream URL, with no channel matching of its own and without ever seeing a
virtual id from the plugin.

`POST /api/v1/me/plugins/matchday/rpc/get-player-events`

The host serves the method because `manifest.yml` declares it with `kind: read`, `audience: player`, `mcp: false` and an
input schema. It is not reachable through the admin route (`/api/v1/plugins/matchday/rpc/...`) and it is not an MCP
tool. The caller needs the `player_features.plugin_rpc` plan feature (default `false`) and a target that allows the Live
cluster; only then does `GET /api/v1/me/capabilities` list it under `plugin_rpc`. The route allows 30 calls per minute
per user and plugin.

This request reads the cache only — a `get-player-events` call never triggers a provider request (the team season
method below is the one exception). Every field is optional:

| Field | Type | Meaning |
| --- | --- | --- |
| `from` | `YYYY-MM-DD` | First local day in the plugin timezone. Defaults to today. |
| `to` | `YYYY-MM-DD` | Last local day in the plugin timezone. Defaults to tomorrow. The span is at most 7 days. |
| `league` | string | One league code from the built-in table (or a dotted ESPN soccer slug). Absent reads every configured league and the league of every configured team. |
| `live_only` | boolean | Keep only the events whose status is `live`. |
| `limit` | integer 1..500 | At most this many events, earliest first. Defaults to 200. |

The plugin answers with one object per event:

```json
{
  "now": 1795953600,
  "timezone": "UTC",
  "from": "2026-11-29",
  "to": "2026-11-30",
  "leagues": [
    {"code": "nfl", "name": "National Football League", "short_name": "NFL", "logo": "https://…", "team_data": true}
  ],
  "events": [
    {
      "id": "401547417",
      "league": "nfl",
      "sport": "football",
      "name": "Detroit Lions at Kansas City Chiefs",
      "start": 1795953600,
      "end": 1795966200,
      "status": "live",
      "period": 2,
      "clock": "03:12",
      "home": {"id": "espn:football:12", "name": "Kansas City Chiefs", "abbreviation": "KC", "logo": "https://…", "score": 14},
      "away": {"id": "espn:football:8", "name": "Detroit Lions", "abbreviation": "DET", "score": 7},
      "updated": 1795953000,
      "channels": [
        {"kind": "event", "managed_channel_ref": {"destination": "target", "name": "Main TV", "id": "matchday-event-401547417"}},
        {"kind": "team", "team": "DET", "managed_channel_ref": {"destination": "input", "name": "Provider A", "id": "DetroitLions.nfl"}}
      ]
    }
  ],
  "truncated": false
}
```

- `id`, `league`, `sport`, `name`, `start` and `end` come from the cached event; `end` is the estimated end from
  the sport's usual length, the same figure `get-events` reports as `stop_unix`.
- `status` is one of `scheduled`, `live`, `final`, `postponed` and `cancelled`; `live` is the value `live_only` keeps.
  `period` is the numeric period and `clock` the provider's clock text.
- `leagues` lists every league the call reads, in read order, also when a league has no event in the range. Each entry
  carries `code` and `name`, plus the optional `short_name` and `logo` of the built-in table. A code the table does not
  know uses the code as its name and has neither short name nor logo. `team_data: true` is present only on an ESPN
  league with team endpoints: the leagues that can have a table (`get-player-standings`) and team seasons
  (`get-player-team-season`).
- `home` and `away` carry `id`, `name`, `abbreviation`, `logo` and `score`, each omitted when the provider has none. They are
  absent for a single-entry event (a race weekend, a tournament day), where the two sides are the event itself.
- `id` of a side is the stable team key `<provider>:<sport>:<provider team id>` (the team's sport, else the event's). It holds
  no league, so the same club keys alike in its league and in a cup. It is omitted when the provider or the team id is
  unknown, or the key would hold a character outside `A-Za-z0-9:._-` or be longer than 128 characters.
- Racing events add `circuit` and `sessions` (the weekend's session names); tennis events add `tournament` and `round`;
  combat-sport cards add `weight_class`. All of them are the stored model fields, never re-derived.
- `updated` is the host clock the event's day was cached at. Its age is the refresh interval of the `refresh-schedules`
  task, so scores and statuses are as fresh as the last run.
- `truncated: true` means the list hit `limit`, the answer's byte budget or the host's cap of 2000 channel references
  per answer; an event that would pass the cap is left for a later call. An event whose own channel list was dropped or
  cut to stay inside the budget or the cap also carries `channels_truncated: true`.

### Channel references

A player call never returns a virtual id. Each channel is a reference the host resolves against the caller's target:

```json
{"kind": "event", "segment": "race", "managed_channel_ref": {"destination": "target", "name": "Main TV", "id": "matchday-event-401547417-race"}}
```

- `destination` is `target` or `input`, `name` the binding the channels were reconciled for, and `id` the managed
  channel id Matchday returned from that reconcile (the first member's id, `…#0`, when `fallback_streams` is
  `failover`, because the playlist carries the members under it).
- A channel belongs to an event when its stored `event_id` is the event's id or the event's id plus the card segment
  (`<event>-race`); `segment` names that part for a racing or combat-sport channel.
- A team channel is listed as `{"kind": "team", "team": "DET", ...}` for a configured `mode: managed` team whose game
  is inside its lifecycle window and is this event. Its `id` is the team's guide id. A team channel is referenced for
  every binding the plugin has planned, because a stored plan lists only the event channels.
- Only channels whose stored window has not ended are referenced; one past its delete or end instant is gone from the
  playlist anyway.

The host replaces each `managed_channel_ref` with `channel: {"virtual_id": …, "name": …, "logo": …}` of the caller's
playlist and removes the whole element when the caller's playlist does not carry that channel. So the client sees:

```json
{"kind": "event", "channel": {"virtual_id": 120345, "name": "NFL: Lions @ Chiefs", "logo": "https://…"}}
```

`"channels": []` means the caller's playlist carries none of the event's channels; it is not an error. An input name
appears only inside `managed_channel_ref.name`, which the host drops with the reference.

### League standings (`get-player-standings`)

`POST /api/v1/me/plugins/matchday/rpc/get-player-standings` answers the league table of one league. It reads the
cache only and never makes a request: only the `refresh-schedules` task writes the table, for every league the player
answer reads whose provider is ESPN and that has team endpoints, at most once an hour per league. A stale table is
served; a failed refresh keeps it.

```json
{"league": "nfl"}
```

```json
{
  "league": "nfl",
  "name": "National Football League",
  "season": "2026",
  "updated": 1795953000,
  "available": true,
  "truncated": false,
  "groups": [
    {
      "name": "American Football Conference",
      "rows": [
        {
          "rank": 1,
          "team": {"id": "espn:football:2", "name": "Buffalo Bills", "abbreviation": "BUF", "logo": "https://…"},
          "stats": [
            {"key": "wins", "value": "13"},
            {"key": "losses", "value": "2"},
            {"key": "pct", "value": ".867"},
            {"key": "gb", "value": "-"},
            {"key": "diff", "value": "+119"},
            {"key": "streak", "value": "W3"}
          ]
        }
      ]
    }
  ]
}
```

- `league` is required and must be a league the player answer reads; an unknown or not configured league is an
  error. A known league without a table answers `available: false` with no groups and no error.
- `groups` are the provider's groups (the conferences of a US league, the league itself for soccer), each with its
  rows in table order: by rank, else the provider's order. A row without a rank takes its playoff seed as its
  `rank`. `rank`
  and the optional `note` (`text`, plus `color` only when the provider's color is a `#RRGGBB` value) come from the
  row. `team.id` is the same favourite-team key as in `get-player-events`.
- `stats` is a fixed, small key set in a fixed order; the player UI translates the keys. Soccer serves `played`,
  `wins`, `draws`, `losses`, `goals_for`, `goals_against`, `diff` and `points`. Every other sport serves `wins`,
  `losses`, `ties`, `pct`, `gb`, `diff` and `streak` — only the keys the provider actually has, and `ties` only when
  some row of the league has a tie count other than zero. Hockey additionally serves `points` and `ot_losses` when
  present. `value` is the provider's display text, not a number the client has to format.
- `season` is the provider's season name and `updated` the host clock the cached table was fetched at; both are
  omitted when the cache holds no table.
- `truncated: true` means the parser bounds (40 groups, 400 rows) or the answer size budget cut the table short.

### One team's season (`get-player-team-season`)

`POST /api/v1/me/plugins/matchday/rpc/get-player-team-season` answers one team's played and coming games, for a
favourite team the plugin does not otherwise know. This is the one player method that may reach ESPN:

```json
{"team": "espn:football:8", "league": "nfl"}
```

`team` is a team key as `get-player-events` carries it in `home.id` and `away.id`; `league` is a league code the
player answer reads. The key is parsed strictly: the provider must be `espn`, the sport must be the sport of the
league's route, and the id must be a provider id. A key of another provider or sport, a league the player answer does
not read, and a league without team endpoints answer `available: false` with `reason: "unsupported"`; a malformed
key or league code is an error.

The fetch is bounded so a player call cannot turn into an ESPN lane:

- a season is cached for three hours; a stale season is served when no fetch is allowed or a fetch fails;
- at most 20 fetches in 10 minutes for the whole plugin, counted before the request (the counter lives in the plugin
  KV store, which all plugin instances share) — over the limit no request is sent and the answer is the stale season
  or `available: false` with `reason: "busy"`;
- the ESPN backoff gate applies as everywhere; each URL is asked once with a two-second total timeout, so even the two
  requests of a soccer team stay below the five-second hook deadline;
- a failed fetch is remembered for five minutes, so a broken team is not asked on every click (`reason: "failed"`
  when no stale season exists);
- seasons live in 128 fixed slots, hashed from league and team; a team that lands in an occupied slot evicts the
  previous season, and the sweep never manages seasons (with at most 200 games per season, the slots bound the
  storage).

Soccer needs both ESPN answers — the plain schedule carries the played games, `schedule?fixture=true` the coming
ones — joined by event id; every other sport needs the one schedule answer. The answer carries the same game shape as
`get-player-events` events, without channels:

```json
{
  "team": "espn:football:8",
  "league": "nfl",
  "now": 1795953600,
  "timezone": "UTC",
  "updated": 1795953000,
  "available": true,
  "bye_week": 6,
  "truncated": false,
  "games": [
    {
      "id": "401872923",
      "league": "nfl",
      "sport": "football",
      "name": "New Orleans Saints at Detroit Lions",
      "start": 1789315200,
      "end": 1789326600,
      "status": "final",
      "home": {"id": "espn:football:8", "name": "Detroit Lions", "abbreviation": "DET", "score": 31},
      "away": {"id": "espn:football:18", "name": "New Orleans Saints", "abbreviation": "NO", "score": 17},
      "channels": []
    }
  ]
}
```

- `games` are sorted by start and bounded at 200; `truncated: true` says the bound or the answer budget cut them.
- `bye_week` is present only when the provider names a bye week (the American schedules).
- `updated` is the host clock the served season was fetched at.

## Limits

| Limit | Value |
| --- | --- |
| Hook call budget | `plugins.max_exec`, default 5 s; the manifest asks for the full clamp (`max_exec_ms: 5000`) |
| Task budget | `plugins.max_task_exec`, default 10 m; the manifest asks for 10 m |
| Memory | manifest `max_memory_mb: 64`, clamped by `plugins.max_memory` (default 128 MB); at most 4 instances |
| KV store | 50 MiB per plugin, 1 KiB per key, 1 MiB per value; larger state is split over numbered keys |
| Managed channels per binding | 10,000 (host limit) |
| Programmes per binding | 200,000 (host limit) |
| Guide channels per binding | 10,000 (host limit) |
| Snapshot size per binding | 64 MiB serialized (host limit) |
| Teams | at most 200 configured teams |
| Team guide programmes | at most 5,000 per team guide; a cut is logged |
| Work per `playlist.loaded` call | 1 s inventory scan budget; at most 4,000 streams and 3 s from hook entry for matching |
| Logos | through the host image cache: 2 MiB per image, 64 MiB per plugin |
| Upstream requests | host outbound HTTP limits: 30 s per attempt, 8 concurrent, 20 per second (burst 40), circuit breaker after 5 failures for 30 s |
| Standings tables | written by the `refresh-schedules` task only: one request per league per hour, 40 groups and 400 rows per table |
| Team seasons from a player call | at most 20 fetches in 10 minutes for the whole plugin, one attempt per URL at a 2 s total timeout; 128 fixed season slots with at most 200 games each |

The match work is bounded: what does not fit into one `playlist.loaded` call is left for the next run. When the
channel or programme budget of a binding runs out, the remaining team guides are omitted and the cut is logged, so the
plan stays inside the host limits.

## Troubleshooting

### A game on a `linear` channel is not found

These channels have no row in the match report, because their names are not matched. Check that the channel has a guide id
in the input, that the guide of the target shows the game with both teams in the title or subtitle, and that a second
update ran after the guide was loaded. The debug log of the plugin names every game it finds this way.

### A stream does not become a channel

Open **Match report** (or call `get-match-report`) and read the stream's category and reason. Channels rejected by the
source's `groups`, `include` or `exclude` regexes are skipped during inventory collection and never enter the report.
For scanned streams, the report categories are `matched`, `failed` (the matcher ran and found no event) and `filtered`
(the stream is not an event stream, names an unconfigured league or was skipped by a user correction). Lifecycle
windows (`create`/`delete`, `include_final_events`, `create_postponed` and exception-keyword `ignore`) are evaluated
later in `playlist.managed-channels`, so a `matched` stream outside its window has no channel in `get-channels` yet.

| Reason | Meaning and fix |
| --- | --- |
| `teams_not_parsed` | The stream name has no recognisable two sides. Give the source a `teams` regex with named groups `team1`/`team2`, or rename the stream. |
| `both_teams_not_found`, `team1_not_found`, `team2_not_found` | The provider's team spelling is unknown. Add an alias (`set-alias`) or a name the cached team list resolves. |
| `no_common_league`, `fixture_not_in_league`, `no_league_detected` | The teams matched, but not to a league both play in, or not to a league the source tracks. Check `leagues` and the league codes. |
| `no_event_found` | The league is known and no game is scheduled in the cached window. Check `leagues`, `days_ahead` and the task schedule. |
| `event_beyond_window` | The stream's date lies beyond the fetched days; the stream matches once the event enters the window. |
| `date_mismatch` | The stream's date does not match any candidate. Check the source's `date`/`time` patterns. |
| `correction_removed` | The correction that pinned this stream was deleted. The stream stays out of the guide until the next match pass rematches it. |
| `not_event`, `league_not_included`, `user_skipped` | Filtered before matching (non-event placeholder, league outside `sources[].leagues` / `leagues`, or `set-correction` to `ignore`). |

A correction (`set-correction`) pins one stream of one input to an event id or hides it from every plan. Provider stream ids
are per provider, so a correction names the input as well as the stream key: pinning stream `10` of `Provider A` leaves
stream `10` of `Provider B` alone. A correction that was removed after it built a stored row shows that row as `failed`
with the reason `correction_removed` until the next match pass matches the stream again.

### Channels appear only shortly before the game

That is the lifecycle window: `same_day` create/delete by default, `before_event`/`after_event` with the buffers. Set
`include_final_events` to keep finished events, and check `timezone` when the day boundary looks shifted.

### No new channels after a settings change

A playlist refresh is required to publish changes; the hook does not trigger one. The task's `auto_update` asks the
host for an update when a window opens or closes, but the host accepts at most one request per plugin per 60 seconds
(`rate-limited`) and answers `busy` when a request is already queued. Trigger an update by hand or wait for the next
scheduled one.

### No programmes in the XMLTV, but channels exist

- A guide channel appears in the target XMLTV only when a channel of the **final** target playlist references its EPG
  id. Reference the guide id from a provider channel (its `tvg-id`, or a mapping that sets `@epg_channel_id`) or use
  `mode: managed`, whose channel carries the guide id.
- The target must include an output that keeps an EPG database (`xtream` or `m3u`). `strm`, HDHomeRun and plugin
  outputs have none; `/xmltv.php` then answers with an empty guide.
- A real XMLTV/ICS source inside the same input wins: when that input's real guide already provides programmes for a
  channel id (case-insensitively), the plugin's programmes for that id are skipped there. Remove the guide from the
  input's `epg:` sources if Matchday should own the id.
- `clear_invalid_epg_ids` and smart matching keep managed ids that have plugin programmes; a channel whose id was
  changed elsewhere no longer finds its programmes.

### `fallback_streams: failover` shows every stream as its own channel

The target must enable failover groups: `options.failover_groups.enabled: true`. Without it the extra members are
separate channels. The plugin cannot detect the target's setting; it always returns the members with a shared
`failover-group` key. See [Failover Groups](../configuration/failover-groups.md).

### A team channel is missing

The guide channel exists only while it is referenced (see above), and a `mode: managed` channel only inside a game
window with a matched stream. `get-teams` reports each resolved team's `schedule_cached` flag, `games` count and
`next_game`, and lists unresolved team entries in `omitted` (unknown team name or unusable `channel_id`); the reconcile
run logs why a resolved team has no managed channel (`no game in its lifecycle window`, `in season, but no game window
is open`, `off-season` or `the game has no matched stream`).

### The plugin is invalid or never loads

An older host reports ``it needs tuliprox 3.4.47 or newer``. A host without `managed-channel-hooks-v1-1` or
`host-v1-4` cannot load the component at all. Approving without all four capabilities leaves the plugin unable to run
its task or its network calls.

### A provider is unreachable

The task keeps the cached schedules until their TTL and the reconcile hook keeps serving the previous plan. Point
`espn_base_url`, `openligadb_base_url`, `jolpica_base_url` or `thesportsdb_base_url` at a proxy or a test server, and check that the plugin has
the `network` capability and that the host's outbound HTTP limits are not exhausted by other plugins.

## License and credits

Matchday is a port of [Teamarr](https://github.com/Pharaoh-Labs/teamarr), Copyright (C) 2025-2026 Pharaoh Labs and
Teamarr contributors, and is licensed under **AGPL-3.0-only**. Modifications Copyright (C) 2026 tuliprox contributors.
The plugin directory carries its own `LICENSE` and `NOTICE`; the host keeps them in the installed package beside the
wasm. While the plugin is installed, the dashboard **Credits** dialog shows the Teamarr attribution and links to
Teamarr and to the plugin source.

OpenLigaDB data is published under the Open Database License (ODbL); see [OpenLigaDB](https://www.openligadb.de).

The port is based on Teamarr v2.27.0, commit `5bf63b47edcffe0d0b9fa7cafffbacbac23ce59d` (2026-11-24). The league table
comes from Teamarr's league seed and the default templates from its template seed. Upstream changes are ported with a
`git diff <commit>..<new>` against a Teamarr checkout; see `plugins/integrations/matchday/UPSTREAM.md`.

## Not yet supported

- **EPG-title matching**: matching a stream through the programme titles of a real guide instead of its name.
- **Further providers**: ESPN, OpenLigaDB, Jolpica-F1, TheSportsDB, MLB Stats, HockeyTech, NASCAR, Squiggle and
  Bell Media are implemented. Other Teamarr providers and their extra sports are not supported yet.
- **DVR recordings**: Matchday does not schedule recordings of the events it knows.
- **Teamarr configuration import**: settings are not migrated from a Teamarr installation.

Until then, the provider's own playlist must name the events recognisably (or the source's custom regexes must
extract them) for a stream to match.
