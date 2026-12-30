# Matchday

Sports channel management for tuliprox. Matchday keeps the schedules of the
configured leagues in its KV store, scans the live streams of the configured
inputs, matches them to the cached events, and returns one numbered managed
channel per event with a pregame, event and postgame guide.

## What it does

- **`refresh-schedules` task** (suggested schedule: every 30 minutes): fetches
  the schedule of every configured league for yesterday, today and the next
  `days_ahead` days, and caches each day separately. Each row in
  `data/leagues.json` names its provider (ESPN by default; unknown dotted codes
  route to ESPN soccer). For ESPN leagues, it fetches the scoreboard per day.
  For `cricket-test`, `cricket-odi` and `cricket-t20i` (men's internationals),
  it fetches ESPN's list of cricket tours per day, then the scoreboard of every
  tour that plays the class.
  For OpenLigaDB leagues (`https://api.openligadb.de`, no API key), it sends one
  season request (`getmatchdata/<shortcut>/<season>`) per league per run, only
  when a window day or a configured team's schedule is stale (season = start
  year, July or later -> that year; up to two requests when the window crosses
  July 1). For Jolpica-F1 (`f1-jolpica`, `https://api.jolpi.ca/ergast/f1`,
  Ergast-compatible, no API key), it sends one season calendar request
  (`<season>/races.json`) per needed season when a window day is stale and
  fetches qualifying, sprint, race results or season driver standings only for
  races overlapping stale window days. For TheSportsDB leagues
  (`super-league`, `rfl-championship`, `https://www.thesportsdb.com/api/v1/json`),
  it sends one `eventsday.php` request per stale window day, completes capped
  days (3 or more events) and forward team schedules (`team_schedule_days_ahead`,
  up to 8 rounds per run) via `eventsround.php`, and when team channels are
  configured, sends one `search_all_teams.php` request per league merged with
  the teams of cached events (the default free key `123` caps `eventsday.php` at
  3 events and lists at 10; a premium TheSportsDB key avoids the caps). For MLB Stats
  leagues (`milb-aaa` and kin, `https://statsapi.mlb.com/api/v1`, no API key), it sends
  one schedule request per stale window day and one range request per configured team.
  For HockeyTech leagues (`echl` and the junior leagues in the provider table,
  `https://lscluster.hockeytech.com/feed`, public site keys), Squiggle (`afl`,
  `https://api.squiggle.com.au`, no API key) and NASCAR (`nascar-cup` and kin,
  `https://cf.nascar.com/cacher`, no API key), it sends one season request per league
  per run when a window day is stale (HockeyTech adds the seasons view for playoff
  flags, Squiggle adds the teams view, and NASCAR stores each race under every day
  its sessions touch). The team schedules of HockeyTech and Squiggle come from the
  season payload with no extra request. For Bell Media leagues (`cfl`, `chl`, `ohl`,
  `whl`, `qmjhl`, `ahl` and `pwhl`, `https://next-gen.sports.bellmedia.ca/v2`, no API
  key), it reads the league calendar and the competitor list once per run and sends
  one schedule request per calendar grouping overlapping the window (a week for the
  CFL, a day for the hockey leagues); team schedules derive from the same range
  fetch. The task runs only
  when an administrator adds a `schedules:` entry of
  type `plugin_task` for it in `config.yml`; the `default_schedule` in
  `manifest.yml` is a suggestion the host does not apply by itself. A day that
  is cached and still inside its TTL is skipped, so a run costs only the
  requests for stale days. The same run caches the team list of every league
  named by a `teams` entry (24 hours; from `getavailableteams` for OpenLigaDB,
  from the teams endpoint for MLB Stats, HockeyTech and Squiggle, from the
  competitor list for Bell Media)
  and the schedule of every configured team (`team_schedule_days_ahead`, 8-hour
  TTL; OpenLigaDB team schedules come from the season payload, with no extra
  request, and an unfinished match 3 hours past kickoff counts as final). Team
  stats and records are not available for OpenLigaDB leagues (the stats step is
  ESPN only). After the schedules, the task also refreshes the standings table
  of every ESPN league the player answer reads that has team endpoints (one
  request per league per hour; a league without a table caches the empty
  answer, and a failed request keeps the cached table). When the set of events whose create window opened, or whose
  delete time passed — or a configured team's game window — changed since the
  last run, the task asks the host for a playlist update; `busy` and
  `rate-limited` are normal and never fail the run. A `rate-limited` request is
  retried by the next run; a `busy` host is taken to have queued the update. The
  same run sweeps cache entries the read window no longer covers and the
  `inv:`/`match:`/`plan:` keys of inputs and bindings no run has used for a few
  generations.
- **Provider backoff**: an HTTP 429 or 403 from a provider is not retried. A
  429 on any provider, 403 answers from three different leagues in a row on
  ESPN, or a single 403 on OpenLigaDB, Jolpica-F1, TheSportsDB, MLB Stats,
  HockeyTech, NASCAR, Squiggle or Bell Media starts one wait for every request to that
  provider (on ESPN the limit is per IP, where a single league that answers
  403 is only a failed day; the other providers each share one host without
  per-league access rules). The wait is the `Retry-After` value, kept between
  1 minute and 6 hours, or without that header 5 minutes, doubled for each
  repeat up to 6 hours. ESPN stores its wait in KV key `espn:backoff`,
  OpenLigaDB in `openligadb:backoff`, Jolpica-F1 in `jolpica:backoff`,
  TheSportsDB in `thesportsdb:backoff`, MLB Stats in `mlbstats:backoff`,
  HockeyTech in `hockeytech:backoff`, NASCAR in `nascar:backoff`, Squiggle
  in `squiggle:backoff` and Bell Media in `bellmedia:backoff`, so a wait outlasts
  the run and a restart, and a wait
  of one provider never stops another. While a wait runs, the task fetches
  nothing from that provider, keeps the cached days and reports
  `espn backoff until <time>` (and the same form for every other provider); a
  successful answer resets the doubling.
  Timeouts and 5xx answers are still tried up to three times.
- **`playlist.loaded` hook**: for the inputs named in `sources`, merges the
  live channels of the configured groups into a per-input inventory. The host
  calls the hook once per batch of `plugins.batch_size` channels and commits KV
  writes after every call, so the inventory and the match report are built
  across the batches of one load: each batch's streams are matched against the
  cached events and merged into the stored results, and every record carries the
  load's pass id. The call that completes the load (every batch index was seen)
  prunes the records and report rows the load no longer sees; an aborted load
  prunes nothing and the next complete load replaces its rows. Bounds: up to
  20,000 merged streams, at most 4,000 matched per call, and a time budget
  counted from hook entry (a 1 s scan and 3 s of matching). Matching starts at a
  rotation cursor of the input and batch index and wraps around, so a batch larger than the bound is
  covered over consecutive calls. The matcher cache generation advances once per
  load, not per batch, so cached failures and matches age by loads. It never
  changes the playlist.
- **`playlist.managed-channels` hook** (`managed-channel-hooks-v1-1`): plans
  the channels with the lifecycle rules at the host clock, assigns numbers,
  renders names, groups and logos through the templates, renders the event
  programme and the pregame/postgame filler, and returns the channels and
  programmes. The plan is stored per binding for sticky numbers and keep-alive.
  A stream whose name changed is let go unless it matches the event again,
  because providers reuse a slot for the next event.
- **Team channels**: one guide channel per configured team, with its schedule
  rendered through a team template (the team's point of view, `.next` and
  `.last` games) and pregame, postgame, idle and offseason filler. A `managed`
  team adds a channel that carries the team's matched game streams inside the
  game window.
- **RPC exports**: `get-events`, `get-match-report`, `get-channels`,
  `get-teams`, `list-aliases`, `set-alias`, `delete-alias`,
  `set-correction`, `delete-correction`.
- **Player API**: `get-player-events`, `get-player-standings` and
  `get-player-team-season` are the exports with `audience: player`.
  A player client calls
  `POST /api/v1/me/plugins/matchday/rpc/get-player-events` and gets the cached
  events with a managed channel reference per channel of its own playlist that
  shows them; the host resolves and drops the references. `get-player-standings`
  reads the league table the refresh task caches (never a request of its own),
  and `get-player-team-season` answers one favourite team's season - the one
  player method that may reach ESPN, under a three-hour cache, a plugin-wide
  budget of 20 fetches in 10 minutes, the ESPN backoff gate and a short
  per-request timeout. See the plugin docs.

Every stream of an event can either fold into one channel (`best_only`, the
default) or become a failover group member (`failover`).

## Setup

1. **Bind the plugin** to a target or an input. Without a binding matchday still
   matches events, but its channels reach no playlist. In the web UI open
   **Sources**, edit the input or target and add matchday under
   **Managed channels**; in `source.yml` use the `managed_channels` key shown
   below. The editor offers matchday only after the plugin is approved and
   enabled (step 5), so do that first when you bind it in the web UI. Input binding adds the channels before target processing, so every
   target using the input sees them; target binding adds them only to that
   target.

   ```yaml
   inputs:
     - name: provider
       type: m3u
       url: https://provider.example/playlist.m3u
       managed_channels:
         - "plugin:matchday"

   sources:
     - inputs: [provider]
       targets:
         - name: Main TV
           managed_channels:
             - plugin: "plugin:matchday"
               stage: after_filter
   ```

2. **Configure the sources** in the plugin settings. A source names the tuliprox
   input and the provider groups to scan:

   ```json
   {
     "sources": [
       { "input": "provider", "groups": ["(?i)live sport|sport"], "leagues": ["nfl", "eng.1"] }
     ]
   }
   ```

3. **Schedule the task.** Add a `schedules:` entry of type `plugin_task` for
   `refresh-schedules` in `config.yml` (or use the task page). The plugin does
   not schedule itself: the `default_schedule` in `manifest.yml` is only a
   suggestion. Run the task once after adding leagues or teams.

4. **Choose the fallback mode.** `fallback_streams: best_only` returns only the
   best stream of an event. `fallback_streams: failover` returns every matched
   stream as its own channel with a shared `failover-group` key. The target must
   have `failover_groups.enabled` for the key to form one group; without it, the
   extra members appear as separate channels.

5. Enable the plugin. Approving the package grants `network`, `storage`,
   `playlist_write` and `image_cache`, and binds `playlist.loaded`,
   `playlist.managed-channels`, `tasks.run` and `rpc.call`.

## Team channels

A `teams` entry names a league and a team. The team may be the provider team id
or any name the cached team list resolves (display name, short name,
abbreviation or location). Matchday then publishes an EPG-only guide channel
with a stable id, `DetroitLions.nfl` by default:

```json
{
  "teams": [
    { "league": "nfl", "team": "Detroit Lions" },
    { "league": "nfl", "team": "8", "channel_id": "lions-hd", "mode": "managed", "lifecycle": "game_days" }
  ],
  "channel_id_format": "{team_name|pascal}.{league_id}",
  "team_schedule_days_ahead": 30
}
```

- **Guide channel**: the id is `channel_id` when set, otherwise rendered from
  `channel_id_format`. Its name and logo come from a team template (the
  `template` of the entry, else the starter for the sport: `Default Team
  (Starter)`, `Soccer Team (Starter)`, `College Team (Starter)`). Its programmes
  are the team's games of the next 14 days with a 6-hour lookback, plus filler.
  The guide channel is EPG-only: it appears in the target's XMLTV when a
  channel of the destination references its id. The programmes are written once
  per binding (once per input, or once per target).
- **Managed channel** (`"mode": "managed"`): while the team has a game inside
  its lifecycle window and the event matcher found a stream for it, Matchday
  returns a managed channel whose EPG id is the guide id and whose URL is the
  best matched stream of that game. The channel is not invented outside the
  window: with no stream there is no channel, and the run reports why (`no game
  in its lifecycle window`, `in season, but no game window is open`,
  `off-season`, `the game has no matched stream`). The guide channel stays.
- **`lifecycle`**: `persistent` (wanted every day), `in_season` (wanted while a
  game starts inside the team schedule lookahead), `game_days` (wanted only
  while a game sits inside its event-channel lifecycle window). A tuliprox
  managed channel needs a URL, so all three shapes still publish the channel
  only while a game window is open and a stream is matched.
- **Limits**: at most 200 configured teams; a team guide writes at most 5,000
  programmes, and the binding stays inside the host limit of 200,000
  programmes and 10,000 channels. A cut is logged.

## Settings

| Key | Default | Meaning |
| --- | --- | --- |
| `leagues` | empty | League codes to track (`nfl`, `nba`, `eng.1`, `ger.3`, `ger.w.1`, `f1-jolpica`, `super-league`, `rfl-championship`, `echl`, `afl`, `milb-aaa`, `nascar-cup`, `cfl`) from `data/leagues.json`, or dotted ESPN soccer slugs. Empty tracks nothing. |
| `days_ahead` | `3` | Days of schedules after today, 1 to 14. |
| `timezone` | `UTC` | IANA timezone name (`Europe/Berlin`) or a whole-hour offset (`UTC+1`, `GMT-5`, `+02:00`). It decides which calendar day an event belongs to. Offsets have no daylight saving time; prefer the IANA name. |
| `espn_base_url` | `https://site.api.espn.com/apis/site/v2/sports` | ESPN site API base URL, for a proxy or a test server. |
| `openligadb_base_url` | `https://api.openligadb.de` | OpenLigaDB REST API base URL, for a proxy or a test server. |
| `jolpica_base_url` | `https://api.jolpi.ca/ergast/f1` | Jolpica-F1 Ergast-compatible API base URL, for a proxy or a test server. |
| `thesportsdb_base_url` | `https://www.thesportsdb.com/api/v1/json` | TheSportsDB JSON API base URL (without the API key segment), for a proxy or a test server. |
| `thesportsdb_api_key` | `123` (when blank) | TheSportsDB API key (write-only credential, redacted from logs). Blank uses the free key `123` (caps `eventsday.php` at 3 events and lists at 10); a premium key avoids the caps. |
| `mlbstats_base_url` | `https://statsapi.mlb.com/api/v1` | MLB Stats API base URL, for a proxy or a test server. |
| `hockeytech_base_url` | `https://lscluster.hockeytech.com/feed` | HockeyTech feed API base URL, for a proxy or a test server. |
| `nascar_base_url` | `https://cf.nascar.com/cacher` | NASCAR schedule feed base URL, for a proxy or a test server. |
| `squiggle_base_url` | `https://api.squiggle.com.au` | Squiggle API base URL, for a proxy or a test server. |
| `bellmedia_base_url` | `https://next-gen.sports.bellmedia.ca/v2` | Bell Media (TSN widget) API base URL, for a proxy or a test server. |
| `teams` | empty | Team channels: `league`, `team`, optional `channel_id`, `mode` (`guide`/`managed`), `lifecycle` (`persistent`/`in_season`/`game_days`) and `template`. |
| `team_schedule_days_ahead` | `30` | Days of team schedules to fetch, 1 to 365. |
| `channel_id_format` | `{team_name\|pascal}.{league_id}` | The id template of a team channel. Tokens: `{team_name\|pascal}`, `{team_name_pascal}`, `{team_name}`, `{team_abbrev}`, `{provider_team_id}`, `{league_id}`, `{league}`, `{sport}`. |
| `cache_logos` | `true` | Serve every emitted logo (channel logo, guide icon, programme art, league and team logos) through the host image cache. A failed fetch keeps the upstream URL. |
| `sources` | empty | Inputs to scan: `input`, `groups` (group regexes; empty scans all), `include`/`exclude` (stream-name regexes), `linear` (name regexes of normal channels whose guide titles are searched for games), optional `leagues` and custom extraction regexes (`teams`, `date`, `month`, `day`, `time`, `league`, `fighters`, `event_name`, `feed_team`). |
| `lifecycle` | see below | `create`/`delete` timing, `pre_buffer_minutes`, `post_buffer_minutes`, `default_duration_hours`, `sport_durations`, `include_final_events`, `create_postponed`, per-league `league_overrides`, `duplicate_mode` (consolidate/separate/ignore), `keywords`, `feed_separation` (with `home_terms`/`away_terms` for extra feed-badge terms; a team name outside the matchup and the `feed_team` regex also name a feed), `ordering`. |
| `numbering` | see below | `range_start` (101), `range_end` (open), `stability` (compact/gap/strict), `gap_size`, `order`, `sport_order`, `league_order`, `priority_teams`, `pins`, `reset_enabled`, `reset_time_minutes`, `timezone`. |
| `channel_group` | `{sport} \| {league}` | The group pattern, a string. Tokens: `{sport}`, `{league}`, `{league_id}`, `{league_abbrev}`, `{exception_keyword}`. |
| `fallback_streams` | `best_only` | `best_only` or `failover`. |
| `templates` | built-in starters | `items` (custom templates, replacing a built-in of the same name), `assignments`, `fallback` (default `Default Event (Starter)`), render preferences, `art_base_url` (empty by default; omits relative programme/filler artwork while event channels fall back to provider team or league logos and team channels fall back to provider team logos). |
| `filler` | all on | `pregame`, `postgame`, `idle` switches and `pregame_minutes`/`postgame_minutes` (0 fills the whole window). |
| `auto_update` | `true` | Ask the host for a playlist update when a lifecycle window opens or closes. |

Unknown or mistyped values are logged and replaced by their default; a bad
configuration never aborts the instance. The schema and the Rust defaults are
kept in step by a unit test.

The `idle` filler register belongs to team channels; event channels only use
pregame and postgame.

`cache_logos` caches the artwork through the host (`cache-image`, capability
`image_cache` and `network`). The `refresh-schedules` task fetches every absolute
(`http`/`https`) logo URL a run can emit and stores the mapping from the upstream URL to the URL this
server serves in KV (`logos/map`); the reconcile hook reads that mapping and
publishes the cached URLs. A URL that is not in the mapping — an unfetched
logo, a failed fetch, or `cache_logos: false` — keeps its upstream URL. The
first reconcile after a new logo appears therefore publishes the upstream URL
until the next task run caches it.

## Providers

Each row in `data/leagues.json` names its provider; ESPN (`espn`) stays the
default, and unknown dotted codes route to ESPN soccer. OpenLigaDB
(`openligadb`, `https://api.openligadb.de`, no API key) serves two leagues,
Jolpica-F1 (`jolpica`, `https://api.jolpi.ca/ergast/f1`, Ergast-compatible,
no API key) serves Formula 1 with full session calendars, qualifying grids,
sprint/race classifications and pre-race driver rosters, and TheSportsDB
(`thesportsdb`, `https://www.thesportsdb.com/api/v1/json`) serves Rugby League
Super League and the RFL Championship. MLB Stats (`mlbstats`,
`https://statsapi.mlb.com/api/v1`, no API key) serves the Minor League
Baseball levels, HockeyTech (`hockeytech`, `https://lscluster.hockeytech.com/feed`,
public site keys) serves the ECHL and the Canadian junior leagues below,
NASCAR (`nascar`, `https://cf.nascar.com/cacher`, no API key) serves the three
NASCAR series with practice, qualifying and race sessions (the feed carries
no classifications or driver roster, so race sessions keep empty results),
and Squiggle (`squiggle`, `https://api.squiggle.com.au`, no API key) serves the AFL,
and Bell Media (`bellmedia`, `https://next-gen.sports.bellmedia.ca/v2`, no API
key) serves the CFL and the Canadian hockey leagues below:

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

The default free TheSportsDB API key (`123`) caps `eventsday.php` at 3 events
and lists at 10; Matchday completes capped days and forward team schedules via
`eventsround.php`, merges `search_all_teams.php` with the home and away teams of
cached events (deduplicated by team id), and configuring a premium
`thesportsdb_api_key` avoids the caps. Forward rounds start from a round seen
in the window or in the stored team schedule, so a team schedule first set up in
a break week (no game in the window) fills once the next game enters the window.
The HockeyTech keys are the public keys the official league websites embed;
they ride in the request URL and stay out of log lines. Team stats and records
are not available for OpenLigaDB, Jolpica-F1, TheSportsDB, MLB Stats,
HockeyTech, NASCAR, Squiggle or Bell Media leagues (the stats step is ESPN only).
OpenLigaDB is community-maintained, and a league shortcut can change between
seasons (Frauen-Bundesliga was `fbl1` in 2025 and is `ffb1` in 2026), so the row
is updated when OpenLigaDB renames it.

## RPC

`POST /api/v1/plugins/matchday/rpc/<method>`; the read methods are also MCP
tools. Every read answer carries a `truncated` flag and, when it was cut, a
`next_offset`; pass it back as `offset` for the next page (`get-channels` pages one
channel list across all bindings in order, `get-match-report` pages the streams).

| Method | Kind | Answer |
| --- | --- | --- |
| `get-events` | read | cached events for a league and date range |
| `get-match-report` | read | per input: matched streams with their event, unmatched streams with their reason, counts |
| `get-channels` | read | the stored plan of one or every known binding |
| `get-teams` | read | the configured teams with their guide id, template, cached schedule and next game |
| `list-aliases` | read | the stored team aliases |
| `set-alias` / `delete-alias` | write | add or remove a team alias |
| `set-correction` / `delete-correction` | write | pin the stream of an `input` (by `stream_key`) to an event id or to `ignore`, or remove the pin |

`get-player-events` is not on this route: it is the player-audience method at
`POST /api/v1/me/plugins/matchday/rpc/get-player-events`, reachable with a player
token whose plan allows `plugin_rpc` (`player_features.plugin_rpc`), and it answers cached events with managed
channel references of the caller's playlist (see `docs/src/plugins/matchday.md`,
"Player API"). The same route serves `get-player-standings` (the cached league
table of one league) and `get-player-team-season` (one favourite team's played
and coming games, fetched from ESPN within the limits named there).

## UI

The menu page lives in `ui/` and follows the host
locale. Its controls, tabs and tables come from the UI kit the server
delivers at `_sdk/ui.css` and `_sdk/ui.js` (with the web UI font);
`ui/common.css` holds only the page layout (notices, pills, groups).
`ui/locales` holds `ar`, `de`, `en`, `es`, `fr`, `ru` and `tr`; every
key of `en.json` exists in all of them. The settings form uses the same files:
each `title` and `description` in `config-schema.json` is a locale key.

## KV state

`events:<league>:<day>` and `team:<league>:<team id>` (schedules),
`teams:<league>` (team lists), `standings:<league>` (standings tables),
`season:<slot>` and `seasonfail:<slot>` (player team seasons and their failed
fetches, in 128 fixed slots hashed from league and team), `espn:season-window`
(the shared season fetch counter), `inv:<input>` (stream inventory),
`match:<input>` (match results), `match:cursor:<input>:<batch>` (match rotation per batch),
`match:pass:<input>` (batch progress of the running load), `plan:<binding>`
(previous plan), `matchcache:<input>` (matcher cache, one per input),
`match:generation:<input>` (the input's load counter the matcher cache ages by),
`state:generation` (the registry's run counter for the age of a sweepable key),
`state:seen` (the last-seen generation of the sweepable keys), `espn:backoff`,
`openligadb:backoff`, `jolpica:backoff`, `thesportsdb:backoff`,
`mlbstats:backoff`, `hockeytech:backoff`, `nascar:backoff`,
`squiggle:backoff`, `bellmedia:backoff` (per-provider rate-limit waits), `aliases`,
`corrections`, `logos/map` (upstream logo URL to cached URL). Values over 1 MiB are split over
numbered keys with an index. Reading a cache entry never deletes it: an expired
day stays readable ("stale but present") and only the refresh task's sweep
removes it.

## Licence

Matchday is a port of [Teamarr](https://github.com/Pharaoh-Labs/teamarr),
Copyright (C) 2025-2026 Pharaoh Labs and Teamarr contributors, and is licensed
under AGPL-3.0-only (see `LICENSE` and `NOTICE`). Modifications Copyright (C)
2026 tuliprox contributors.

OpenLigaDB data is published under the Open Database License (ODbL); see
[OpenLigaDB](https://www.openligadb.de).

The league table in `data/leagues.json` comes from Teamarr's league seed; the
default templates come from Teamarr's template seed. The provider, cache TTLs,
timezone handling, event model, matching, lifecycle, numbering, template and
filler modules are ports of `teamarr/providers/espn`,
`teamarr/services/sports_data.py`, `teamarr/utilities/{cache,event_dates}.py`,
`teamarr/core/types.py`, `teamarr/consumers/matching`, `teamarr/consumers/lifecycle`,
`teamarr/database/channel_numbers.py`, `teamarr/templates`,
`teamarr/consumers/filler`, `teamarr/consumers/team_processor.py`,
`teamarr/consumers/team_epg.py`, `teamarr/services/team_channel_manager.py`,
`teamarr/database/teams.py` and
`teamarr/providers/{mlbstats,hockeytech,nascar,squiggle,bellmedia}`.
