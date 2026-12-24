# 📊 Playlist Target Analytics ("Playlist > Stats")

Tuliprox computes content and electronic program guide (EPG) statistics for each target during every playlist update cycle.
These metrics are stored locally in the target storage directory and visualized in the Web UI under **Playlist > Stats**.

---

## 1. Web UI Overview

The **Stats** page is located in the sidebar under the **Playlist** section, directly below **Update**:

- **Update**: Manual playlist refreshes and execution details. It also shows, per target, how many live channels,
  movies and series the last update published and when that update ran; the figures link to this Stats page.
- **Stats**: Content KPIs, input-to-output ratios, EPG source health, and unmapped channel export.
- **Explorer**: Catalog inspection for live channels, VOD, and series.
- **EPG**: Timeline program guide and channel mapping status.
- **Playlist settings**: Target-level playlist configuration and tuning.

The viewer overlays manual item overrides on the stored playlist, so an item can be corrected in place — see
[Playlist Item Overrides & Playlist Explorer](../configuration/playlist-overrides.md).

### Permissions

- **`playlist.read`**: Required to open the Stats page, inspect target metrics, and download the CSV exports (unmapped channels, catch-up without EPG).
- **`playlist.write`**: Required to trigger the **Update now** action from the header.
- **`web_ui.landing_page: playlist_stats`**: Can be configured in `config.yml` as the initial dashboard landing page.

---

## 2. Page Layout and Metrics

### 2.1 Header and Target Selection

- **Target selector**: Switches the view between configured targets.
- **Update now button**: Visible only with `playlist.write` permission; triggers `POST /api/v1/playlist/update` for the selected target.
- **Meta line**: Displays configured output types, assigned inputs, relative time and duration of the last update, and the next scheduled run.

### 2.2 Key Performance Indicator (KPI) Cards

1. **Live**: Total live channels and count of distinct channel groups.
2. **Movies**: Total VOD entries and count of distinct categories.
3. **Series**: Total series entries and count of resolved episodes. Episodes are counted only when resolved during processing
   (M3U series entries or Xtream series episodes). When only part of the series is resolved, the count is a lower
   bound shown as "16+" with the tooltip "Only partially resolved"; without any resolved series it shows "—".
4. **EPG Coverage**: Percentage and count of live channels with guide data matched to a retained EPG channel.
5. **Catch-up**: Total live channels offering archive playback, alongside the maximum catch-up archive window in days.

### 2.3 Input vs. Output & Group Distribution

- **Input vs. Output bars**: Compares raw input channel counts against final curated output counts per cluster (`Live`, `Video`, `Series`),
  showing the percentage kept after filtering, mapping, and deduplication.
- **Largest live groups**: Top 5 channel groups by live stream count.

### 2.4 EPG Coverage Panel

- **Coverage ring**: SVG gauge visualizing the percentage and exact counts of mapped versus unmapped live channels.
- **Guide window**: The guide horizon expressed in days and the maximum programme end date across all mapped channels.
- **EPG sources breakdown**: Lists each EPG source contributing to the target:
  - **Input**: Source input name.
  - **Label**: File name or host of the EPG URL.
  - **URL**: Full configured EPG source URL below the label. It follows the `sanitize_sensitive_info` setting: when
    enabled (the default), hosts, credentials and sensitive query values are masked like in log output.
  - **Type**: Format (`XMLTV` or `ICS`).
  - **Guide horizon**: Retained guide span in days.
  - **Last fetch**: Relative time of the last successful fetch, or the last failure timestamp with short error text.
  - **Mapped channels**: Number of target channels drawing guide data from this source.
  - **Status badge**: `OK` or `Error`.
- **Missing EPG by group**: Distribution of unmapped live channels across the top 4 groups plus an aggregated "Other" bucket.
- **Export unmapped channels**: Downloads `analytics_unmapped.csv` for the selected target.

### 2.5 Catch-up Panel

Below the input/output and EPG panels, one panel summarizes archive playback for the selected target.
Snapshots written before this panel existed have no catch-up section, and the panel stays hidden for them.
A channel counts as catch-up when the published output advertises an archive for it: Xtream `tv_archive`,
M3U catch-up attributes, or a timeshift. Channels switched off by mapping or override never count.
A failover group is one published channel and counts once.

- **KPIs**: Catch-up channel count with share of live channels, average archive depth (median in the
  subtext), longest archive, and catch-up channels without EPG.
- **Archive depth**: Channel counts for 1, 2-3, 4-6, 7, and 8+ days, plus channels whose depth is unknown.
- **By type / by input**: Catch-up counts by catch-up mode (`xtream`, `default`, `append`, `shift`,
  `flussonic`, ...) and by source input.
- **By group**: Up to 50 groups with live count, catch-up count and share, deepest archive, and catch-up
  channels with EPG. Groups past the cap are reported as a single omitted count.
- **Export catch-up without EPG**: Downloads the catch-up channels that have no guide data as CSV.
- **Where catch-up is lost**: For live channels that had catch-up at the input, the panel shows how many remain
  after the filters and after the mappings, how many are published, and the stage breakdown of the losses
  (filter, mapping, duplicate, bouquet, hidden override, catch-up switched off by an override, plugin, persist
  filter). A channel counts as lost either
  because it was removed or because it stayed but lost its catch-up; a mapping that removes catch-up on
  purpose shows up here as information, not as an error. Failover group members folded into one published
  channel are reported as merged, not as a loss. Losses are counted at the real stage borders of the
  configured processing order inside the passes that run anyway; the affected-channel list is capped at
  500 rows and both the page and the CSV say when the list was cut.
- **Catch-up per output**: One row per configured output with `Supported` or `Not supported` status and the
  carried and dropped counts of published catch-up channels. HDHomeRun and STRM do not carry catch-up.
- **Export catch-up losses**: Downloads the affected channels as CSV with one row per loss
  (`name,group,input,stage,reason`); a closing `list_truncated` row reports losses past the list cap.

### 2.6 All Targets Table

An overview table summarizes metrics across every configured target:

| Column | Description |
| :--- | :--- |
| **Target** | Target name; clicking a row selects the target in the detail panel. |
| **Output** | Configured output formats (`Xtream`, `M3U`, `HDHomeRun`, `STRM`). |
| **Live** | Live stream count. |
| **Movies** | Movie (VOD) count. |
| **Series** | Series count. |
| **Episodes** | Episode count when known, "N+" when partially resolved, otherwise "—". |
| **EPG** | Visual coverage bar and percentage. |
| **Catch-up** | Catch-up channel count with share of live channels. The tooltip shows average depth and the count without EPG. |
| **Updated** | Relative timestamp of the last update run. |
| **Status** | Operational status badge. |

---

## 3. Status Classification Rules

Each target displays one of four operational status badges:

| Status | Condition |
| :--- | :--- |
| **`Error`** | The most recent playlist update run for the target failed (`success: false`). |
| **`EPG stale`** | An assigned EPG source failed during the last update run, or the retained guide window ends within 24 hours. |
| **`OK`** | The target updated successfully and its guide data extends beyond 24 hours without source errors. |
| **`No data`** | The target has never been updated yet (`analytics: null`). |

---

## 4. Storage Files

Analytics data is persisted during target finalization:

| File Path | Description |
| :--- | :--- |
| `<storage_dir>/<target_name>/analytics.json` | JSON snapshot of `TargetAnalyticsDto`, written atomically via temporary file and rename. |
| `<storage_dir>/<target_name>/analytics_unmapped.csv` | RFC 4180 CSV export of unmapped live channels with header `group,name,epg_channel_id,input`. |
| `<storage_dir>/<target_name>/analytics_catchup_without_epg.csv` | RFC 4180 CSV export of catch-up channels without EPG with header `group,name,epg_channel_id,input,type,days`. The `days` field is empty when the channel states no depth. |
| `<storage_dir>/<target_name>/analytics_catchup_loss.csv` | RFC 4180 CSV export of live channels that had catch-up at the input and lost the channel or the catch-up during processing, with header `name,group,input,stage,reason`. The list holds at most 500 rows; losses past the cap leave one closing `list_truncated` row. |
| `<storage_dir>/input_<input_name>/status.json` | Input status file containing `epg_sources` with sanitized source labels, fetch timestamps, and errors. |

Writing analytics is non-blocking: storage write errors are logged as warnings and do not fail target publication.

- **Published run**: new metrics and a new unmapped CSV are written.
- **Failed run**: previous metrics are kept and marked `success: false`; without a previous snapshot, this run's
  metrics are written as failed. The CSV is not touched.
- **Empty run** (nothing published): previous metrics and CSV are kept, only the run time is updated.
- CSV fields starting with `=`, `+`, `-` or `@` are prefixed with `'` so spreadsheets do not evaluate them.

---

## 5. REST API Endpoints

Target analytics and unmapped exports are exposed through the v1 REST API:

### `GET /api/v1/playlist/analytics`

Returns summary analytics, next scheduled update times, and execution details for all configured targets.

- **Permission**: `playlist.read`
- **Response**: JSON array wrapped in `{"targets": [...]}`. Targets without prior updates return `analytics: null`.

### `GET /api/v1/playlist/analytics/{target_id}/unmapped.csv`

Streams the stored CSV file of live channels without guide data for the given target ID.

- **Permission**: `playlist.read`
- **Response**: `text/csv; charset=utf-8` stream with
  `Content-Disposition: attachment; filename="{sanitized_target_name}-unmapped.csv"`; when sanitizing leaves an empty
  name, the file is named `target-{target_id}-unmapped.csv`.
- **Status Codes**: `200 OK` on success, `404 Not Found` if no unmapped CSV exists.

### `GET /api/v1/playlist/analytics/{target_id}/catchup-loss.csv`

Streams the stored CSV file of live channels that had catch-up at the input and lost the channel or the
catch-up during processing for the given target ID.

- **Permission**: `playlist.read`
- **Response**: `text/csv; charset=utf-8` stream with
  `Content-Disposition: attachment; filename="{sanitized_target_name}-catchup-loss.csv"`; when sanitizing leaves an empty
  name, the file is named `target-{target_id}-catchup-loss.csv`.
- **Status Codes**: `200 OK` on success, `404 Not Found` if no catch-up loss CSV exists.
