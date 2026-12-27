# Host API

A component reaches the host only through the imports of its world. The host interface is `host` in
`plugins/plugin-api/wit/tuliprox-plugin.wit`. The outbound HTTP import is `wasi:http/outgoing-handler@0.2.12`. Everything else
the SDK offers is built on those imports. The component has no file system or socket of its own.

## Host functions

| Function | Signature (WIT) | Notes |
| --- | --- | --- |
| `log` | `log(level, msg)` | Buffered per plugin, see [Logs](#logs) |
| `kv-get` | `kv-get(key) -> result<option<list<u8>>, kv-error>` | Needs capability `storage` |
| `kv-set` | `kv-set(key, list<u8>) -> result<_, kv-error>` | Needs capability `storage` |
| `kv-delete` | `kv-delete(key) -> result<_, kv-error>` | Needs capability `storage` |
| `get-config` | `get-config() -> string` | The plugin's settings as JSON, with `${env:VAR}` references resolved |
| `now-unix` | `now-unix() -> s64` | Unix seconds from the host clock. See [Determinism](#determinism-contract) |
| `cache-image` | `cache-image(url) -> result<string, string>` | Needs capabilities `image_cache` and `network`. Returns a URL served by this server |
| `cache-image-with-headers` | `cache-image-with-headers(url, headers) -> result<string, string>` | In `host-v1-1`. Needs `image_cache` and `network`. Returns a URL served by this server |
| `request-playlist-update` | `request-playlist-update(targets) -> result<string, string>` | In `host-v1-2`. Needs capabilities `playlist_write` and hook `playlist.managed-channels`. See [Requesting a playlist update](#requesting-a-playlist-update-host-v1-2) |
| `enqueue-job` | `enqueue-job(lane, args) -> result<string, string>` | In `host-v1-3`. Queues a job on the [job queue](../configuration/jobs.md); the capability depends on the lane. See [Queueing jobs](#queueing-jobs-host-v1-3) |
| `job-status` | `job-status(lane, id) -> option<job-info>` | In `host-v1-3`. Only for jobs this plugin queued |
| `cancel-job` | `cancel-job(lane, id) -> result<_, string>` | In `host-v1-3`. Only for jobs this plugin queued |
| `guide-programmes` | `guide-programmes(target, channel-ids, start, end) -> result<list<guide-programme>, string>` | In `host-v1-4`. Needs capability `playlist_write` and hook `playlist.managed-channels`. See [Reading the stored guide](#reading-the-stored-guide-host-v1-4) |
| `run-process` | `run-process(program, args, env, stdin, timeout-secs) -> result<process-output, string>` | Needs capability `process`. Starts a local program and waits. See [Running programs](./security.md#running-programs) |

The `kv-error` cases are `quota-exceeded`, `key-too-large`, `value-too-large`, and `unavailable(string)`.

Without a capability the call is refused at run time, not at load time: a KV call without `storage` returns
`unavailable("the plugin has no storage capability, so it has no KV store")`, and `cache-image` or
`cache-image-with-headers` without both capabilities returns an `err` string. `get-config` is not gated. It returns the
plugin's own settings with secrets resolved, and only to that plugin's own instances (`backend/plugins/src/host_fns.rs`).

`cache-image` and `cache-image-with-headers` also return `err`, and the plugin keeps the upstream URL, when the server's
resource cache is disabled, when the image is over 2 MiB, when the plugin's 64 MiB image quota is spent, or when the
type is `image/svg+xml` (`backend/plugins/src/image_cache.rs`). In CLI mode there is no resource cache, so it always
returns `err`.

`cache-image-with-headers` (defined in `interface host-v1-1` and imported by `media-input-plugin` and `host-v1-1-plugin`)
allows plugins to pass custom request headers when fetching upstream artwork (e.g. for authenticated CDNs or media
servers). It enforces strict safety rules:

- Headers matching the hop-by-hop and connection denylist (`Host`, `Connection`, `Transfer-Encoding`, `Keep-Alive`,
  `TE`, `Trailer`, `Upgrade`, `Proxy-*`) are dropped.
- Limits are enforced: at most 64 headers, at most 256 bytes per header name, at most 4,096 bytes per header value, and
  at most 16 KiB total header bytes. Exceeding any limit returns an `err`.
- Sensitive privacy rule: header values are never logged or exposed in debug traces.
- Backward compatibility: `host-v1-1` is an additive interface; 1.0.0 components that do not import it continue to load
  and link cleanly.

`run-process` returns `err` without the `process` capability, for a malformed request (an empty program, more than 256
arguments, over 1 MiB of input, a NUL byte, an invalid environment name), when the program cannot be started, and when it
is still running after `timeout-secs` (1 to 300; it is then killed). A program that ran and failed is `ok` with its
`status`; `status` is `none` when a signal ended it (`backend/plugins/src/process.rs`).

The SDK wraps these functions. The names below are those of `plugins/plugin-sdk/src/`:

- `log` with `trace`, `debug`, `info`, `warn` and `error` macros, which take any `AsRef<str>`.
- `kv` with `get`, `set`, `delete`, `get_str`, `set_str`, `get_json`, `set_json`, `set_ttl`, `get_fresh`, `set_json_ttl`
  and `get_json_fresh`.
- `images::cache(url)` and `images::cache_with_headers(url, headers)`, `clock::now_unix()` and `config::raw()`.
- `http` with `Request` builders (`get`, `post`, `put`, `delete`, `header`, `bearer`, `body`, `json`, `timeout`,
  `total_timeout`, `send`), a `Client` with defaults, `Response` with `status`, `header`, `text`, `json` and
  `error_for_status`, and free functions `get` and `get_json`. It is built on `wstd` 0.6.8 and runs with
  `block_on` inside synchronous exports. `timeout` bounds connect, first byte and between bytes, each on its own;
  `total_timeout` bounds the whole send, body included.

The `kv` TTL helpers store an expiry in front of the value, using `now-unix`. Read a value written with `set_ttl`
with `get_fresh` (or the JSON twin), not with `get`.

## Requesting a playlist update (`host-v1-2`)

A managed-channel plugin can ask the host to run a playlist update, so a scheduled task that learns
about new event channels can publish them without waiting for the next scheduled refresh:

```wit
request-playlist-update: func(targets: list<string>) -> result<string, string>;
```

The result is the run id. `targets` holds target names; an empty list resolves to every target that
has a managed-channel binding of this plugin (target binding), or that consumes an input with such a
binding. When the empty list resolves to none, the call returns `err` and no update runs. Disabled
targets and inputs are not resolved.

Names are compared case-insensitively. A request carries at most 64 distinct names of at most 256
bytes each; a longer name or a name beyond that count is refused as `unknown-target:<name>` (the name
is truncated to 256 bytes in the error) and consumes no rate-limit slot.

Permission: the plugin must hold capability `playlist_write` and hook `playlist.managed-channels`;
otherwise the call fails with `forbidden`. This is the same pair a managed-channel binding requires.
Only the plugin's live-hook environment may call this: the throwaway environment of a candidate
`init` and the settings-migration environment answer `forbidden`, even when the manifest has the hook.

Errors:

- `busy`: the [playlist update queue](../configuration/jobs.md) is full, or this plugin already has the lane's
  `per_plugin_limit` of updates waiting (default 4), whichever way it queued them. A request for the same work
  as an update that is still waiting is folded into it instead and returns that update's run id; a
  request during a running update is accepted and runs after it.
- `rate-limited`: the plugin already had an accepted request in the last 60 seconds.
- `forbidden`: the capability or hook is missing, or an empty target list resolved to no binding.
- `unknown-target:<name>`: a named target does not exist or is disabled.
- `unavailable`: the host has no update queue (CLI mode, or no handler installed).

The rate limit is at most one **accepted** request per plugin id per 60 seconds. Requests the host or
the app rejects (`busy`, `unknown-target:<name>`, `unavailable`) do not consume the slot. The slot map
lives in the plugin system, keyed by plugin id, so it survives a plugin reload.

The host logs every accepted request at info level with the plugin id and targets.

**Loop warning:** never call `request-playlist-update` unconditionally from a hook that runs inside an
update: the managed-channel reconcile, an EPG hook, or `events.on-event` with `playlist.update` (that
event arrives after an update finishes). Each call queues the next update, so the server updates back
to back forever. If you react to update events, compare the event's run id (or a time stamp/state you
keep in KV) and skip the request for your own run.

The SDK wraps it as `playlist::request_update(&targets)`. New plugins should prefer
`enqueue-job` with lane `playlist_update` (below): it has no 60-second rate limit, and the plugin
can follow and cancel the update it queued.

## Queueing jobs (`host-v1-3`)

Long-running work runs as jobs on the host's [job queue](../configuration/jobs.md). A plugin can queue
work there, follow it and cancel it:

```wit
enqueue-job: func(lane: string, args: string) -> result<string, string>;
job-status: func(lane: string, id: string) -> option<job-info>;
cancel-job: func(lane: string, id: string) -> result<_, string>;
```

`args` is a JSON object; what it holds and what the plugin needs depends on the lane:

| Lane | `args` | Needs |
| --- | --- | --- |
| `playlist_update` | `{"targets": ["name", ...], "stored_inputs": false}` | Capability `playlist_write`. An empty list means every target with a managed-channel binding of this plugin, and also needs the hook `playlist.managed-channels`. `stored_inputs: true` builds from the stored playlist of every input the targets read, without a provider download, whatever the input's `cache_duration` |
| `library_scan` | `{"force_rescan": bool}` | Capability `system_jobs` |
| `geoip_update` | `{}` | Capability `system_jobs` |
| `imdb_ratings_update` | `{}` | Capability `system_jobs` |
| `plugin_task` | `{"task": "<task id>"}` | Nothing: one of the plugin's own manifest `tasks` |

The result is the job id. A request for the same work as a job that is still waiting is folded into
that job and returns its id, so asking twice queues once; for `geoip_update` and `imdb_ratings_update`
a running download answers the request too. A `plugin_task` request follows the task's
manifest `concurrency`: with `queue` one request waits behind a running run, with `skip` a request
while the task waits or runs returns the id of that run.

Errors of `enqueue-job`:

- `forbidden`: the capability or hook is missing, or the call came from a candidate `init` or a
  settings migration.
- `unknown-lane:<lane>`, `invalid-args:<reason>` (also: the lane's feature is disabled, such as the
  local library), `unknown-target:<name>`, `unknown-task:<id>`.
- `queue-full`: the lane's queue is full. `source-limit`: this plugin already has the lane's
  `per_plugin_limit` of jobs waiting (default 4), or the lane's `per_source_limit` is reached.
- `unavailable`: no job queue (CLI mode, or the server is shutting down).

`job-status` returns `none` for an unknown id and for any job the plugin did not ask for; a job its request was
folded into counts as its own (`requested_by` lists every requester). `job-info`
holds the `id`, `lane`, `state` (`queued`, `running`, `succeeded`, `partial`, `failed`, `cancelled` or
`expired`), `summary`, the queue `position` while waiting, `error`, and `result-json`: what the job
produced (scan counts, rows loaded, a task's run). Finished jobs stay readable while they are in the
lane's history (`history_size`).

`cancel-job` removes a waiting job or asks a running one to stop. Errors: `not-found` (also for a job
of another plugin), `not-cancellable` (a library scan or a database download cannot stop midway, or another plugin, a user or a
schedule waits on the job too because its identical request was folded into it),
`finished`, `unavailable`.

## Reading the stored guide (`host-v1-4`)

A managed-channel plugin can read the programmes of a few channels from the guide that the last update
stored for a target:

```wit
guide-programmes: func(target: string, channel-ids: list<string>, start: s64, end: s64)
    -> result<list<guide-programme>, string>;
```

The answer holds the programmes that overlap `[start, end)` (Unix seconds), ordered by the position of the
channel in `channel-ids` and then by start. `guide-programme.channel` is that position. A channel without a
guide has no programmes in the answer, and a programme without a title is left out. During an update the
guide is the one of the previous update.

Limits: 200 channel ids of 256 bytes each and 14 days per call. The answer ends after 5000 programmes; a
plugin that gets so many asks again from the channel the answer ended in. When a single channel fills the
whole answer, it has to go on with the next channel, or use a shorter time range: the same request gives the
same answer. The host waits at most 2 seconds. A channel id that differs from the guide only in upper and lower
case is found as well.

Errors: `forbidden`, `invalid-args:<reason>`, `unknown-target:<name>`, and `unavailable` (the target has no
stored guide, it could not be read, or CLI mode).

The SDK wraps it as `guide::programmes(target, &channel_ids, start, end)`.

The host logs every queued job at info level with the plugin id, lane and job id.

**Loop warning:** as with `request-playlist-update`, never queue unconditionally from a hook that runs
inside the queued work, or from `events.on-event` with `job.changed` or `playlist.update`: every
finished job would queue the next.

The SDK wraps it in `jobs`: `queue_playlist_update(&targets)`, `queue_stored_playlist_update(&targets)`, `queue_library_scan(force)`,
`queue_geoip_update()`, `queue_imdb_ratings_update()`, `queue_task(task_id)`, the general
`enqueue(lane, &args)`, `status(lane, id)` and `cancel(lane, id)`. Tests use `mock::set_enqueue_result`,
`mock::job_requests`, `mock::set_job` and `mock::cancelled_jobs`.

## Playlist loaded batches (`source-hooks-v1-1`)

`playlist.loaded` runs once per batch of `plugins.batch_size` items (default 500) for one input load.
A plugin that keeps a per-input inventory cannot tell one call from the next, so the additive
`source-hooks-v1-1` interface passes the position of the call in the input pass:

```wit
record loaded-batch {
  pass: u64,    // host-minted id of the input pass
  index: u32,   // 0-based index of this call
  count: u32,   // number of calls in the pass (>= 1)
}

on-playlist-loaded-batch: func(input-name: string, batch: loaded-batch, channels: list<channel>)
    -> result<list<channel-change>, string>;
```

A **pass** is every call the host makes to one plugin for one input load. `pass` is the same for
every call of the pass and differs for the next pass, including across process restarts. The calls of a pass are
sequential, and the KV writes a call makes commit when that call returns, so `index == 0` can
clear the inventory and each call adds its batch; `index + 1 == count` closes it.

A component exports either `source-hooks` or `source-hooks-v1-1`, never both; exporting both is
rejected at load. The manifest hook id stays `playlist.loaded` for both. A 1.0 component keeps
receiving `on-playlist-loaded` with just the channels.

The SDK exposes it as trait `SourceHooksV1_1` with the public struct
`LoadedBatch { pass, index, count }` (`plugins/plugin-sdk/src/hooks.rs`).

### Background mode

A plugin that only reads what an input loaded (an inventory, a matcher) can set
`resources.playlist_loaded: background` in its manifest. The playlist update then does not wait for it:

- After the inline `playlist.loaded` plugins ran, the host streams the items the plugin's `scope:` matches into a
  spool file under the plugin data directory and continues the update at once. A disk-backed playlist is never
  loaded into memory for it; one spool serves every background plugin of the input and is deleted after the last
  pass read it.
- The plugin runs its pass from that spool in the background, with the same batches and pass ids as inline.
- Its channel changes are ignored, and it is left out of the hook's fingerprint, so it never changes a playlist.
- Per plugin and input one pass runs at a time. A newer load waits for it and replaces an older waiting load.
- A failure counts on the circuit breaker as usual, but never aborts a target, whatever `fail_mode` says.

The default is `inline`. The key requires the `playlist.loaded` hook. An older host ignores the key and runs the hook
inline.

## Storage limits

From `backend/plugins/src/kv.rs`:

| Limit | Value |
| --- | --- |
| Quota per plugin | 50 MiB |
| Maximum key | 1024 bytes |
| Maximum value | 1 MiB |

Uninstalling a plugin keeps its KV data unless the uninstall request asks for `purge_kv=true`.

## Logs

From `backend/plugins/src/logs.rs`:

- A plugin keeps the last 1000 log lines. `GET /api/v1/plugins/{id}/logs` returns them. The query takes a minimum
  level, a start time and a limit.
- Lines are rate limited to 100 per 1000 ms window, across all instances of the plugin. Lines over the limit are
  dropped and counted, and one warning with the count is logged when the window closes.
- A message longer than 4096 bytes is truncated and marked `…[truncated]`.
- Every line is also written to the server log, with the target `plugin::<id>`.
- Resolved secret values are replaced with `********` in the line before it is buffered or logged. This is an exact
  text match, so a secret that the plugin has transformed (encoded, split, cut) is not recognised. Never log a secret.

## Outbound HTTP

Source: `backend/plugins/src/http.rs`.

| Limit | Value |
| --- | --- |
| Attempt timeout | 30 seconds |
| Operation deadline | 35 seconds |
| Maximum request body | 16 MiB |
| Maximum response body | 16 MiB |
| Maximum request headers | 64, and 16 KiB of header bytes |
| Concurrency | 8 requests at a time per plugin |
| Rate | 20 per second, burst 40 |
| Circuit breaker | opens after 5 failures, for 30 seconds |

Each plugin has its own executor, so one plugin's failures do not exhaust another's limits.

The client never follows redirects. A 3xx response reaches the guest, and each hop is a separate request under the same
limits. Guest request-option timeouts can tighten the limits, never widen them.

The host does not retry. The guest's HTTP library decides that.

The client uses the host's proxy and TLS settings. It does not apply the destination resolver that filters resource
requests. The network capability is described in [Security Model](./security.md).

## Time and CPU

- Hook calls have a deadline set by `plugins.max_exec` (default `5s`), clamped by the manifest's `resources.max_exec_ms`.
- Scheduled task runs have a deadline set by `plugins.max_task_exec` (default `10m`), clamped by the task's `max_exec_ms`.
- Media provider `resolve-stream` and `resolve-image` calls have their own deadline: 5 s by default, set by the manifest's
  `resources.resolve_ms` and clamped to 1 ms ... 30 s.
- The engine checks its epoch every 10 ms. The wall-clock limit has one second of slack beyond the CPU deadline
  (`backend/plugins/src/runtime.rs`).
- `stream.inject-headers` runs under a 50 ms clamp for the whole step, see [Hook Reference](./hooks.md).
- Input and output provider calls run under ten times the hook deadline, never above `plugins.max_task_exec`.

## Memory and instances

- A plugin's memory is `resources.max_memory_mb` in its manifest, clamped to `plugins.max_memory` (default `128MB`).
- All instances together use at most `plugins.max_total_memory` (default `512MB`).
- At most `plugins.max_instances` instances of one plugin run at once (default 4). A manifest's
  `resources.max_instances` is clamped to that ceiling (`backend/plugins/src/runtime.rs`).

## Plugin directories and search order

The `plugins.directories` list specifies the search directories holding plugins. Relative entries are resolved
against the config directory. When the list is empty, tuliprox searches `plugins.directory` (default `plugins`,
resolved to `<config>/plugins`) alone, preceded by `/app/plugins` when that directory exists (the bundled plugins
of the container image). In Docker the default is therefore `[/app/plugins, /app/config/plugins]`, and installs land
on the config volume.

`plugins.directory` serves as the target directory for custom plugin installations and uploads when `directories` is
not configured. Bundled plugins (such as `/app/plugins`) are listed separately and are not affected. In the Web UI, it
is labelled **Custom plugins directory** on the Plugins page's Updates card (as well as on the Config page); relative
paths stay relative to the config directory (default `plugins`, resolving to `<config>/plugins`), and default values
(`plugins` or empty) are omitted from `config.yml`. The UI shows the list of effective search directories as muted
text (bundled first, custom last). When `plugins.directories` or the environment variable `TULIPROX_PLUGINS_DIRS` is
set, `directory` is overridden and the field is displayed as read-only. Saving a changed directory triggers an
immediate reload and rescan of the plugin system without requiring a restart or config hot reload.

```yaml
plugins:
  enabled: true
  directories:
    - /app/plugins       # Bundled official plugins
    - /app/user-plugins  # Custom or user-mounted plugins
```

The environment variable `TULIPROX_PLUGINS_DIRS` replaces the list. Separate entries with `,` or the platform's
path separator (`:` on Unix, `;` on Windows).

Directories are searched in the order listed. If multiple directories contain a plugin with the same ID, the later
directory takes precedence (overrides earlier entries). The last entry in `directories` serves as the target directory
for plugin installations and uploads via the Web UI, so it must be writable and should be persisted.

## The `plugins:` limits

The host limits above are set in the `plugins:` block of `config.yml` (`shared/src/model/config/plugins.rs`). A
manifest's `resources:` can only ask for less.

| Key | Default | Meaning |
| --- | --- | --- |
| `max_total_memory` | `512MB` | All instances of all plugins together |
| `max_memory` | `128MB` | One instance. The manifest's `resources.max_memory_mb` is clamped to it |
| `max_exec` | `5s` | One hook call. The manifest's `resources.max_exec_ms` is clamped to it |
| `max_task_exec` | `10m` | One scheduled task run |
| `stream_header_ttl` | `60s` | How long injected stream headers are reused |
| `max_instances` | `4` | Concurrent instances of one plugin |
| `batch_size` | `500` | Items per hook call, at most 10000 |

Each plugin entry in `plugins.plugins[]` also has `priority` (default 100, lower runs first).

`plugins.repositories[]` lists the marketplace sources:

```yaml
plugins:
  repositories:
    - id: community
      name: Community plugins
      url: ${env:TP_MARKETPLACE_URL}   # the repository's marketplace.json
      enabled: true
```

`id` follows the plugin id shape (lowercase letters, digits and `-`, 3 to 41 characters) and is unique. `name` and
`url` must not be blank. `url` is the direct `https://` address of the repository's `marketplace.json`, and may be a
`${env:VAR}` reference: the reference is what is stored and shown, the value is looked up when the source is used. Other
schemes, an unset reference and a url that is not valid are config errors that name the source, at startup and on
a config reload. `enabled` defaults to `true`. Removing a source leaves the plugins installed from it in place.

## Rpc and tasks

- An rpc request body is at most 64 KiB. The result is at most 256 KiB. Rate is 10 per second with a burst of 20
  (`backend/plugins/src/rpc.rs`).
- A task result is at most 2048 bytes (`backend/plugins/src/tasks.rs`).

## SDK helpers

- `metrics!{ "key", "Label" => value, unit = "x", severity = Warn; }` builds the `collect-metrics` result.
- `events::EventExt::typed()` decodes an event payload into `TypedEvent` variants. See
  [Events, Notifications and Providers](./events-notifications-inputs.md).
- `tasks::Router` dispatches a `tasks.run` call on the task id.
- `rpc::Router` dispatches a `rpc.call` on the method name.
- `notify::delivery_for_status(status, retry_after)` turns an HTTP status and a `Retry-After` header into the `DeliveryError`
  of a notification plugin (2xx delivered, 408 and 429 retried, 5xx except 501 and 505 transient, the rest permanent).
  `notify::parse_retry_after` reads the header in seconds or as an HTTP date (at most 24 h) and `notify::iso8601` writes a
  Unix time as `YYYY-MM-DDTHH:MM:SSZ`.
- `notify::sections_of(payload)` reads the event's channel-neutral `sections` (`Section { heading, lines }`) out of a
  notification's `payload`, and `notify::markdown::{sections, lines, escape_line}` turn them, or plain text, into escaped
  markdown for services that render it: bold headings, hard line breaks, and a leading `>`, `#`, `-`, `+` or `1.` escaped
  so event text cannot become a quote, a heading or a list.
- `Secret<T>` wraps a secret value. Its `Debug` and `Display` print `********`, and it does not implement `Serialize`.
  `expose()` gives the plain value.

## Mock host for unit tests

The SDK's `mock` module replaces the host on non-wasm32 targets. Its functions are `reset`, `set_config`, `set_now`,
`advance`, `set_kv_unavailable`, `kv_snapshot`, `logs`, `set_cached_image`, `cached_images`, `cached_headers`,
`cached_images_with_headers`, `http_respond`,
`http_respond_with`, `http_fail` and `http_requests`. The template's unit test uses `mock::reset` and `mock::set_config`, then calls
`plugin::Settings::reload()` because a unit test has no `init`. Run it with `cargo test` in the rendered plugin
directory. No tuliprox server is needed.

## Determinism contract

A hook's output must be a function of its input batch, its settings, its KV state and the host clock. The wall clock
is not an input: the SDK has no `SystemTime` shim on purpose. Read time with `clock::now_unix()`, and cache any
network result the output depends on in the KV store, so a second run sees the same data. KV writes count as a plugin
change: they feed the plugin fingerprint.

The host builds a fingerprint per plugin: a digest over its id, version, wasm hash, resolved settings and ABI. The
processing report (`PipelineStats.plugins`) carries the digest, so a change of plugin or setting shows up as a change
of fingerprint. `GET /api/v1/plugins/{id}/stats` shows the version, wasm hash and ABI.

For determinism checks only, the server reads the environment variable `TULIPROX_PLUGIN_FROZEN_CLOCK=<unix seconds>`
and freezes the plugins' `now-unix` (and a task's `scheduled-at`) at that time. Host-side timing, such as the metrics
throttle, the header TTL cache and log timestamps, keeps the wall clock. It logs a warning at start. Do not set it in
normal operation. The
check is: start the server twice on the same input and config with the same frozen clock, and compare the outputs
byte for byte. `plugins/examples/hf-epg-matcher/demo/CHECKS.md` (Check 3) and
`plugins/examples/sports-enricher/demo/CHECKS.md` (section 6) spell it out for two examples.

For crash-recovery testing only, the environment variable `TULIPROX_PLUGIN_TEST_CRASH_AT=<stage>` aborts the process at a
named stage of a package replacement (an approved update, a rollback, or a boot update): `journaled`, `prior_retained`,
`pin_swapped`, `entered`, `reloaded`, `checked` or `committed`. The next start then recovers the plugin from its activation
journal before plugins load. The server logs a WARN at start and right before it aborts when the variable is set. It is
read from the environment only, and it is never for production.

### Local test marketplace

To try a marketplace on your machine, serve `marketplace.json` and the packages over plain HTTP on localhost and start
the server with `TULIPROX_PLUGIN_MARKETPLACE_ALLOW_HTTP=1`. The variable is read on every fetch. It permits `http://`
catalog and package URLs and local or loopback destinations, which are refused otherwise, and it logs a warning each
time. It is for development only: do not set it in normal operation. See
[Publishing to a Marketplace](marketplace-publishing.md) for the format.
