# ⏳ Background Job Queue (`jobs`)

Long-running background work goes through a job queue. Each kind of work has
its own **lane**: a queue with its own size, parallel limit, history and
metrics.

| Lane                  | Work                     | Read / change permission           |
| :-------------------- | :----------------------- | :--------------------------------- |
| `playlist_update`     | Playlist updates         | `playlist.read` / `playlist.write` |
| `library_scan`        | Local library scans      | `library.read` / `library.write`   |
| `geoip_update`        | GeoIP database downloads | `system.read` / `system.write`     |
| `imdb_ratings_update` | IMDb ratings downloads   | `system.read` / `system.write`     |
| `plugin_task`         | Plugin task runs         | `system.read` / `system.write`     |
| `alias_account_check` | Alias account checks     | `system.read` / `system.write`     |

The `alias_account_check` lane runs the scheduled [alias account checks](config.md#task-types). It sends one login at a
time, whatever `max_parallel` says.

Every playlist update goes through `playlist_update`, whoever starts it:

| Source             | Started by                                                    | Default priority |
| :----------------- | :------------------------------------------------------------ | :--------------- |
| `api`              | The Web UI or `POST /api/v1/playlist/update`                  | high             |
| `mcp`              | An MCP client                                                 | high             |
| `media_server`     | A media-server input refresh                                  | high             |
| `failover`         | Applying failover group changes                               | high             |
| `plugin`           | A plugin's `request-playlist-update`                          | normal           |
| `schedule`         | A `PlaylistUpdate` schedule                                   | low              |
| `boot`             | `update_on_boot`                                              | low              |
| `metadata_trigger` | Background metadata resolution finishing for a target's input | low              |

Library scans, GeoIP and IMDb downloads come from their schedules, the Web UI
and REST API, MCP, and startup (an IMDb download when the ratings table is
missing or its URL changed).

## Configuration

Every lane takes the same keys. A lane left out takes the defaults.

```yaml
jobs:
  playlist_update:
    queue_size: 16        # jobs that may wait at once
    history_size: 30      # finished jobs kept for the history view
    max_parallel: 1       # jobs that may run at once
    pending_ttl_secs: 0   # drop a job that waited this long; 0 = never
    per_source_limit: 0   # waiting jobs one source may hold; 0 = no limit
    per_plugin_limit: 4   # waiting jobs one plugin may hold; 0 = no plugin-specific limit
    persist_pending: false # keep waiting jobs across a restart
    persist_history: true  # keep finished jobs across a restart
    max_run_secs: 0       # stop and flag a job that runs this long; 0 = never
    retry_attempts: 0     # extra attempts after a failed run; 0 = never retry
    retry_backoff_secs: 30 # wait before the first retry; doubles each time, up to an hour
    wait_alert_secs: 0    # raise `job.alert` when a job waits this long; 0 = never
  library_scan: {}
  geoip_update: {}
  imdb_ratings_update: {}
  plugin_task:
    max_parallel: 4       # the one lane whose default is not 1
  alias_account_check: {}
```

| Key                  | Type | Default | Range          | Description                                                                                                                                                                                                                                |
| :------------------- | :--- | :------ | :------------- | :----------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `queue_size`         | Int  | `16`    | 1 – 1024       | How many jobs may wait. A request beyond that is refused with `409`.                                                                                                                                                                       |
| `history_size`       | Int  | `30`    | 0 – 1000       | Finished jobs kept in memory for the history view and the API.                                                                                                                                                                             |
| `max_parallel`       | Int  | `1`     | 1 – 16         | How many jobs may run at the same time. Jobs that touch the same target or input never run together, whatever this is set to.                                                                                                              |
| `pending_ttl_secs`   | Int  | `0`     | 0 – 604800     | A job that waits longer than this is dropped and recorded as `expired`. `0` keeps it until it runs. Applies to a job's initial wait, not automatic retries (which were already accepted once and do not expire).                           |
| `per_source_limit`   | Int  | `0`     | ≤ `queue_size` | How many waiting jobs one source (one plugin, one user, one schedule) may hold. A request beyond that is refused with `429`. `0` is no limit.                                                                                              |
| `per_plugin_limit`   | Int  | `4`     | ≥ 0            | How many waiting jobs one plugin may hold when it queues work through `host-v1-3::enqueue-job`. `0` is no plugin-specific limit; a lower `per_source_limit` still applies. A value above `queue_size` is allowed and simply never reached. |
| `persist_pending`    | Bool | `false` | –              | Save waiting jobs to `<storage_dir>/jobs/<lane>.json` and queue them again at startup.                                                                                                                                                     |
| `persist_history`    | Bool | `true`  | –              | Save finished jobs to `<storage_dir>/jobs/<lane>.history.json`, so the history still says why an overnight run failed after a restart.                                                                                                     |
| `max_run_secs`       | Int  | `0`     | 0 – 604800     | Flag a job that has run this long as timed out and stop it. A job that cannot be stopped midway (a library scan, a database download) is only flagged and reported. `0` lets a job run as long as it needs.                                |
| `retry_attempts`     | Int  | `0`     | 0 – 10         | Extra attempts after a failed run. Only a failure is retried: not a cancelled, partial or timed-out job. `0` never retries.                                                                                                                |
| `retry_backoff_secs` | Int  | `30`    | 0 – 604800     | Wait before the first retry; each further retry waits twice as long. Every wait, including the first, is capped at one hour.                                                                                                               |
| `wait_alert_secs`    | Int  | `0`     | 0 – 604800     | Raise a `job.alert` when a job has waited this long without starting. `0` is never.                                                                                                                                                        |

The block can also be edited in the Web UI under **Config → Jobs**. Changes
apply at once: raising `max_parallel` starts waiting jobs straight away, and
lowering `queue_size` refuses new requests but drops nothing already waiting.

### The maintenance lanes

`library_scan`, `geoip_update` and `imdb_ratings_update` each write one
database, so each runs one job at a time whatever `max_parallel` says. A
request while an identical one is still waiting is folded into it, so repeated
clicks or overlapping schedules queue one run. These jobs cannot be stopped
once they run - a scan or a download stopped midway would leave its store half
written - so `cancellable` is `false` for a running one and cancelling it
answers `409`. A waiting one can always be cancelled.

A library scan holds the library gate while it runs, so a playlist update's
library rescan skips rather than overlaps it.

What a finished job produced is in its `result`: the scan counts of a library
scan, `{"rows": n}` for an IMDb update, and `{"error_kind": ...}` for a failed
maintenance job.

`POST /api/v1/library/scan` answers `202` with the job's `job_id`. The GeoIP and
IMDb update endpoints queue their job and answer when it finished, with the
same status codes as before. A queued request that is cancelled or expires
before it runs answers `409`: the download did not
happen.

### The plugin task lane

Every run of a plugin's manifest task is a `plugin_task` job: a scheduled fire, an operator's "run
now" (`POST /api/v1/plugins/{id}/tasks/{task}/run`), and a run the plugin queued itself. Different
tasks run side by side, up to `max_parallel` (default 4); one task never runs twice at once.

A scheduled or plugin-queued fire follows the task's manifest `concurrency`: with `queue` one fire
waits behind a running run and later fires fold into it, with `skip` a fire while the task still
waits or runs is dropped. A manual run always queues, ahead of waiting fires, and its request answers
once the run ended, with the same body and status codes as before. A running task job can be
cancelled: the task's guest call is dropped, as a plugin reload does.

### Plugins queueing jobs

Plugins can queue jobs in any lane through `host-v1-3::enqueue-job`, follow them with `job-status` and
cancel them with `cancel-job`; see [Queueing jobs](../plugins/host-api.md#queueing-jobs-host-v1-3).
A plugin sees and cancels only the jobs it queued, may hold at most `per_plugin_limit` waiting jobs per lane, and its
jobs carry the source `plugin` with the plugin id, so `per_source_limit` counts each plugin apart.

### Updates and running streams

Updates run on threads of their own. On Linux these threads have a low priority, so a running stream gets the processor
first and an update uses what is left. This needs no setting. On other systems the threads are separate, with normal
priority. If streams still stutter during an update, leave `process_parallel` off and spread the schedules, so that one
update runs at a time.

### Running updates in parallel

`process_parallel` in `config.yml` is the one switch for update concurrency.
While it is off, updates are fully sequential - inputs and targets in
configured order within a run, and one run at a time - so the playlist queue
runs one update at a time whatever `jobs.playlist_update.max_parallel` says (the
server logs a warning, and Config → Jobs shows a notice). With it on,
`max_parallel` is how many updates may run at once.

What keeps concurrent runs correct is the update itself, not the queue. Every
run takes its locks process-wide, in a fixed order, and releases each with its
phase:

1. the input's `sequential_group`, if it has one: inputs sharing a group never
   refresh at the same time, in one run or across runs;
2. the input itself (a staged overlay nests inside its provider input): two runs
   never refresh or write the same input at once;
3. the target commit lock: two runs never publish the same target at once.

Runs that read the same EPG source (same source type, URL, request method,
effective headers and ICS `max_download_bytes` limit) also share its download: a
run reuses a copy fetched within the two minutes after that download completed, so
parallel updates download it once. Sequential updates share it too when the next
run reaches the download step within those two minutes. A later run fetches its
own unless the input's `cache_duration` still covers its stored copy, which is
checked first. Within one run, an EPG source is downloaded at most once.

The queue knows the same resources - the targets a job updates, the inputs those
targets read, and those inputs' sequential groups (`target:<name>`,
`input:<name>`, `sequential_group:<id>`) - and does not start a job that would
only wait on one of them. Two jobs that share any of them run one after the
other. A job waiting on a shared resource is never overtaken by a same-priority or
lower-priority job behind it in queue order (priority, then arrival); a
higher-priority request or **Move to front** can still go ahead of it, and **Move
to front** puts a job ahead of every earlier one, including ones that share its
resources. An update of every target touches everything, so it always runs alone.

The queue works out a job's resources from the sources it will run against,
each time it considers starting it: a reload while the job waits, or a restart
with persisted jobs, cannot leave it holding the wrong targets or inputs. The
run then reads exactly that sources snapshot, so what it reserved and what it
touches always agree. A job's targets are resolved at that moment too:

* a scheduled update resolves its target names, and fails if one no longer
  exists rather than updating every target;
* an update queued with target ids keeps them while the sources are unchanged;
  after a change it is resolved again by target name. One that pins more than
  names - an input action, a contents replacement, or an `If-Match` scope -
  fails instead, and asks to be requested again.

Parallel updates also share the provider connections and the machine's CPU and
disk. Give inputs on one provider account a common `sequential_group`, start
with `max_parallel: 2` and watch provider limits before going higher.

### Retries, the run-time limit and the history

* **Retries.** With `retry_attempts: 2` a job that fails goes back in the queue under the same id, waits
  `retry_backoff_secs` before the first retry (then twice as long before the second, capped at an hour) and runs
  again. The waiting job shows
  the attempt number and why the last run failed. A job waiting out its backoff does not hold back other jobs that
  need the same target or input. Cancelling it, or a cancelled, partial or timed-out run, ends the retries. A
  failure the queue knows would repeat is not retried at all: an update whose target no longer exists (or whose
  sources changed since it was queued), a plugin task that is unknown, and any job that fails because the server is
  shutting down. Other failures that need a person to fix them will simply fail again, so leave retries off for
  lanes where that is the usual cause.
* **Run-time limit.** A job past `max_run_secs` is marked `timed_out` and asked to stop; when it stops it is
  recorded as `failed` with that reason, and it is not retried. The limit is checked when it passes, so a job
  that ignores its stop request keeps running and stays flagged.
* **History.** Finished jobs are kept in `<storage_dir>/jobs/<lane>.history.json` unless `persist_history` is
  `false`, and loaded again at startup. A finished job that failed, was partial, expired or was cancelled shows a
  **Retry** button: it queues the same work again as a new job. That needs what the job ran with, which is only held
  in memory, so a job loaded from disk after a restart cannot be retried. **Clear history** forgets a lane's
  finished jobs, on disk too.

### Pausing a lane

**Pause** on the Jobs page, `POST /jobs/{lane}/pause` or the MCP tool `pause_job_lane` hold a lane: running jobs
finish, waiting and new ones stay in the queue until the lane is resumed. Every lane is paused on its own.

* A pause survives a restart, and so do the jobs waiting behind it, also without `persist_pending`. The mark is the
  empty file `<storage_dir>/jobs/<lane>.paused`.
* Scheduled runs that fall into a pause are made up once: repeated runs of the same work fold into one waiting job,
  which starts when the lane is resumed.
* Waiting jobs do not expire and raise no waiting alert during a pause. Their time goes on where it stopped.
* A request that is only answered when its job is done (a GeoIP or IMDb download, a manual plugin task run) is refused
  with `409` and the reason `paused`.
* `queue_size` still applies, so different jobs can fill the queue of a lane that stays paused for long.

### Persisting waiting jobs

A persisted job keeps the target and input ids it was resolved to and the
sources revision they were resolved against. If the sources changed before the
restart, the job is resolved again when it is about to start, as described
above: by target name, or it fails when it pinned an input action, a contents
replacement or a scope. It never updates whatever now owns its old ids.

## Queue behaviour

* **Order:** higher priority first, then arrival order. **Move to front** puts
  a waiting job ahead of everything else.
* **Duplicates:** a waiting request with the same request key as a new request
  absorbs it. The caller gets the waiting job's run id, and `merged_requests`
  goes up. That key includes `resolve_on_start`, so a schedule merges with a
  waiting run of the same schedule, while a manual request gets its own job.
  Playlist updates and library scans never merge into a running job, because it may have
  started before the change that prompted the new request. GeoIP and IMDb
  downloads do: a request while a download runs gets that download's job id
  and result, because a second download straight after one would fetch the
  same file.
* **Cancelling** a waiting job removes it. Cancelling a running playlist update
  stops it the way the one-hour update deadline does: work still preparing is
  abandoned, targets already being written finish, and the job ends `cancelled`.
* **Shutdown:** the queue stops starting jobs. Waiting jobs are saved if
  `persist_pending` is on.

In the Web UI, waiting and running jobs can be selected - by their checkboxes,
by select-all for the jobs shown in a section, or by a regex over the job
title, source or lane - and cancelled together after one confirmation. The
page cancels them one after another and reports how many were cancelled and
how many could not be; a job that finished in the meantime counts as could not
be cancelled and does not fail the rest. Selecting needs the lane's write
permission, like the single **Cancel** action.

## REST API

All paths are under `{web_ui_path}/api/v1`. The routes need a login; reading a
lane then needs the lane's read permission and cancelling or reordering its
write permission (see the table above). A lane you may not read answers `404`
and is left out of `GET /jobs`.

| Method   | Path                        | Answer                                                                                                                                                                                                               |
| :------- | :-------------------------- | :------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `GET`    | `/jobs`                     | Every lane you may read: settings, queued and running jobs, history, metrics.                                                                                                                                        |
| `GET`    | `/jobs/metrics`             | Only the metrics of each lane.                                                                                                                                                                                       |
| `GET`    | `/jobs/{lane}`              | One lane. `404` for an unknown lane.                                                                                                                                                                                 |
| `GET`    | `/jobs/{lane}/{id}`         | One job, waiting, running or in the history.                                                                                                                                                                         |
| `DELETE` | `/jobs/{lane}/{id}`         | Cancel. A waiting job comes back `cancelled`; a running one comes back with `cancel_requested: true` and finishes later. `409` if it already finished or cannot be stopped while running.                            |
| `POST`   | `/jobs/{lane}/{id}/promote` | Move a waiting job to the front. `409` if it is not waiting.                                                                                                                                                         |
| `POST`   | `/jobs/{lane}/{id}/retry`   | Queue a finished job again as a new job: `202` with its id. `409` if the job did not fail, was not partial, expired or cancelled, or if the server restarted since; `409`, `429` or `503` when the queue refuses it. |
| `DELETE` | `/jobs/{lane}/history`      | Forget the lane's finished jobs. Answers `{ "cleared": n }`.                                                                                                                                                         |
| `POST`   | `/jobs/{lane}/pause`        | Start no further job of the lane until it is resumed. Answers `{ "lane": ..., "paused": true }`.                                                                                                                     |
| `POST`   | `/jobs/{lane}/resume`       | Start the waiting jobs again. Answers `{ "lane": ..., "paused": false }`.                                                                                                                                            |

`POST /api/v1/playlist/update` answers `202` with the run id, which is also the
job id. When the queue refuses a request, the body is:

```json
{
  "error": "The job queue is full (16/16 waiting); retry this request later",
  "reason": "queue_full",
  "lane": "playlist_update",
  "queued": 16,
  "queue_size": 16,
  "retry_after_secs": 42
}
```

with status `409` for `queue_full` and `paused`, and `429` for `source_limit`. A
`Retry-After` header comes with all of them except `paused`. The retry hint is the lane's recent mean run time divided
by `max_parallel`, or 30 seconds before the first job has finished.

### Metrics

Each lane reports, since the process started:

* request counts: `submitted`, `accepted`, `merged`, `rejected_full`, `rejected_source_limit`
* job counts: `started`, `succeeded`, `partial`, `failed`, `cancelled`, `expired`, `restored`
* `queued` and `running` now, plus `peak_queued` and `peak_running`
* `wait` and `run` durations (`samples`, `avg_ms`, `p95_ms`, `max_ms`) over the most recent 256 jobs
* `success_rate`: partial runs count as half; cancelled and expired jobs are left out
* `last_success`: when each target and input last had a job succeed

## Events

Every change to a job is published as `job.changed`. Its payload is
`{ "change": ..., "job": { ... } }`, where `change` is one of `queued`,
`merged`, `promoted`, `started`, `progress`, `cancel_requested`, `retrying`, `timed_out`, `delayed` or `finished`.
The Web UI receives it over the websocket - a session only gets the jobs of
lanes it may read - and plugins can subscribe to it like any other event. Plugins get the event
without who asked (`source.id` and `requested_by` ids, such as API user names or other plugins)
and without the job's `result`; the kind of source stays. It is not a notification: a playlist update already notifies
`playlist.update` itself.

### Alerts

Three things only the queue knows are also published as `job.alert`, which notification channels can carry
(`warn` for a wait, `error` for the others) and plugins can subscribe to:

| Reason              | When                                                                                                  |
| :------------------ | :---------------------------------------------------------------------------------------------------- |
| `timed_out`         | A running job passed the lane's `max_run_secs`.                                                       |
| `waited_too_long`   | A waiting job passed the lane's `wait_alert_secs`, once per job. A retry's backoff is not a delay.    |
| `retries_exhausted` | A job that was retried failed its last attempt. A failure that is not retried never raises this.      |

The payload is `{ "reason", "lane", "job_id", "summary", "attempt", "after_secs", "error" }`. A job's ordinary
failure is not an alert: the feature that ran it reports that itself (`playlist.update`, `library.scan.failed`,
`scheduled_task.failed`). Subscribe to `job.alert` in `messaging.notify_on` or a channel's `routing.notify_on`.
Alerts for the same lane, reason and job summary share a deduplication key, so a repeated alert (for example a nightly
job timing out again) is suppressed inside the channel's suppression window.
