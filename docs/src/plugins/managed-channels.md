# Managed channels

`ManagedChannelHooks` supplies plugin-owned live channels to an existing input or a selected
target. There is one hook, one SDK API and no separate input provider or insertion package.
The hook is unreleased: its original input-name-only signature was updated before release.
Rebuild local managed-channel plugins against this contract.

## Select the destination

Configure bindings on the input or target in `source.yml`. The source editor exposes the
same **Managed channels** controls on those blocks, including the target insertion point.
Only enabled plugins providing `playlist.managed-channels` can be added in the editor;
a configured but unavailable plugin can still be removed. Duplicate references within one
destination are rejected, including attempts to bind one plugin before and after filtering.

```yaml
inputs:
  - name: provider
    type: m3u
    url: https://provider.example/playlist.m3u
    managed_channels:
      - "plugin:sports-bridge"

sources:
  - inputs: [provider]
    targets:
      - name: Main TV
        filter: 'Group ~ "News"'
        managed_channels:
          - plugin: "plugin:sports-bridge"
            stage: after_filter
        output:
          - type: m3u
            filename: main.m3u
```

Each reference is the string `plugin:<id>`. Input bindings are a list of those references.
Target bindings are objects with `plugin` and optional `stage` (default `after_filter`).
The example deliberately shows both placements; normally select one for the integration.

| Placement | Result |
| --- | --- |
| Input | Merge after provider inventory hooks, before all target processing. Every target using that input can receive the channels. |
| Target `before_filter` | Only this target receives the channels; its processing filter evaluates them. |
| Target `after_filter` (default) | Only this target receives the channels; they bypass its processing filter. |

The target point follows the Filter stage in its configured `processing_order`. Only
remaining rename/map stages run on newly inserted channels; use the default filter-first
order when those stages should process them. Sorting, numbering, EPG and output processing
still run. Persist/output filters and bouquet restrictions still apply. Input cluster
exclusions cannot be bypassed. Staged overlays cannot have independent input bindings;
attach a binding to the provider parent or target instead.

Bindings are reconciled once per destination before its processing, with insertion delayed
to the configured point. A target binding is not called once per source input. The existing
`playlist.after-filter` inventory hook runs before after-filter managed channels enter,
so it does not discover the integration's own generated output. The managed request contains
allowed input names, not a copy of the filtered provider inventory; inventory and external
integration state remain the plugin's responsibility.

## Plugin contract

```yaml
capabilities:
  playlist_write: true
hooks: [playlist.managed-channels]
```

The WIT interface is `managed-channel-hooks`, its world is `managed-channel-plugin`, and
its SDK trait is `ManagedChannelHooks`. Implement `reconcile(&ManagedChannelRequest)`.
The SDK prelude includes `ManagedChannel`, `ManagedChannelRequest`, `DestinationKind` and
`InsertionPoint`.

```rust,ignore
impl ManagedChannelHooks for Bridge {
    fn reconcile(req: &ManagedChannelRequest) -> Result<Vec<ManagedChannel>, String> {
        // req.kind: Input or Target
        // req.name: destination input/target name
        // req.point: Input, BeforeFilter or AfterFilter
        // req.inputs: source inputs the host permits for this binding
        load_channels_for_destination(req)
    }
}
```

`load_channels_for_destination` is the integration's own logic, e.g. a lookup of the channel
list maintained by its HTTP handlers. A returned entry contains:

- `id`: stable plugin-owned identity, independent of name, URL and return order.
- `source_input`: **required**, and must match one of `req.inputs`.
- `value`: a `Channel` with name/title/group, playback URL, EPG ID, logo and number.

For an input binding, `req.inputs` contains that input only. For a target binding it contains
the target's available source inputs that allow live channels. The host sets each returned
channel's origin from `source_input`; `value.input_name`, `value.input_stream_id`, `handle`
and `extra` cannot override it. The pipeline routes each channel through that source's
playback configuration, headers, credentials, connection limits and EPG processing.
An out-of-scope origin rejects the entire new snapshot. If an input is removed or excludes
live channels, cached fallback channels using that input are also excluded.

## Ownership, persistence and failures

A successful complete list replaces this plugin's contribution to this binding. New IDs
add channels, existing IDs update them, omitted IDs remove them, and `Ok([])` deliberately
clears the contribution. No reconciliation action can delete provider channels or another
plugin's channels. Normal target filters can still filter them.

Snapshots are isolated by plugin, destination kind/name and insertion point. Changing an
insertion point uses a separate fallback snapshot, while retaining the same channel identity
for the same plugin/destination/source/managed ID. Different targets cannot borrow each other's
fallback. Keep the stream type stable for a managed ID: native runtime identity includes type.

Errors, traps, timeouts, resource exhaustion, invalid results and failed snapshot writes retain
the previous successful contribution. Without a prior success, a failure contributes nothing.
Duplicate IDs, whitespace/control characters in IDs, invalid origins and URLs other than
`http(s)://` or `provider://<name>/...` are rejected before any replacement. IDs are at most 256 bytes. Only live, live-unknown, live-hls and
live-dash streams in the live cluster are supported.

The host atomically persists snapshots under
`<plugins data_dir>/.managed-channels/<plugin-id>/bindings/<scope-hash>.json`, separately from
plugin KV. Corrupt or unreadable snapshots become processing errors rather than an intentional
deletion. Snapshots survive restart/reload. A failed circuit breaker serves its last-good
contribution until reset/reload; `abort-target` does not disable fallback for this hook.

Removing a binding or disabling/unapproving/removing its plugin stops its contribution on the
next processing run. Snapshots remain for re-enabling; uninstall with `purge_kv=true` deletes
the owner's snapshots. Raw provider caches are never rewritten with managed channels, and
input overlays preserve lazy disk-backed processing.

Limits: 10,000 channels and 16 MiB serialized snapshot per binding (`managed-channel-hooks`
v1.0; see below for v1.1). Existing hook memory, instance and execution limits apply.
Concurrent calls for one binding are serialized.

A playlist refresh is required to publish changes. The hook itself does not trigger a refresh;
a plugin with `playlist_write` and `playlist.managed-channels` can ask the host to run one with
[`request-playlist-update`](./host-api.md#requesting-a-playlist-update-host-v1-2) (an empty target
list resolves to its own bindings). Dispatcharr and similar integration APIs belong to the
integration plugin.

## Contract v1.1 (`managed-channel-hooks-v1-1`)

Plugins that also provide failover keys and XMLTV guide data export
`managed-channel-hooks-v1-1` (world `managed-channel-plugin-v1-1`, SDK trait
`ManagedChannelHooksV1_1`) instead of `managed-channel-hooks` (a component cannot export
both):

```wit
record managed-channel-v1-1 {
  id: string,
  source-input: string,
  value: channel,
  failover-group: option<string>,
}

record reconcile-result {
  channels: list<managed-channel-v1-1>,
  programmes: list<epg-programme-v1-1>,
  guide-channels: list<epg-channel>,
}

reconcile: func(req: request) -> result<reconcile-result, string>;
```

- **Failover groups (`failover-group`)**: trimmed non-empty keys (at most 256 bytes, no
  control characters) map to `failover_group`. When the target enables
  `failover_groups.enabled`, channels sharing the same key form one failover group whose
  member priority is the final playlist order: managed channels follow the provider channels
  of the same group, and among managed channels the returned order applies. Keys are opaque:
  the host only trims them and folds ASCII case, so a key keeps quality words and is never
  rewritten by alias or ignore rules the plugin does not know.
- **Programmes and guide channels**: `programmes` attach EPG entries by `channel` ID
  (case-insensitive) to returned managed channels or to `guide-channels`.
  - Managed channels use their channel name as display name and `logo` as icon; guide
    channels use their own `names` and `icon`.
  - Real XMLTV/ICS sources take precedence inside the input whose guide provides the ID: when
    that input's real guide already provides programmes for a channel ID (case-insensitively),
    plugin data for that ID is skipped there. Across inputs the target guide merges by
    programme window: on an exact start/stop collision the real programme stays, and plugin
    programmes at other windows are kept.
  - Guide channels are EPG-only and appear in the target XMLTV only when at least one
    channel in the final target playlist references their ID; unreferenced guide channels
    are pruned.
  - Smart matching and `clear_invalid_epg_ids` preserve managed EPG IDs that have plugin
    programmes, even on inputs without an `epg:` configuration.
  - On a target binding, EPG-only guide channels attach to one input slice of the target (the
    first target input carrying managed data, or the target's first input otherwise), so a
    provider channel of another input that references a guide channel ID is not kept by
    `clear_invalid_epg_ids` or matched by smart matching.
- **Validation and limits**: every programme requires `stop > start`, a non-empty `channel`,
  and a `channel` matching either a returned channel's `epg-id` or a `guide-channels` entry
  (case-insensitively). Managed channel `epg-id`s and guide channel IDs must be non-blank, at most
  256 bytes with no control characters, and guide channel IDs must be case-insensitively unique.
  Any validation failure rejects the
  entire snapshot and retains the previous last-good snapshot (v1 and v2 snapshots are both
  supported on read).
  Limits per binding: 10,000 channels, 200,000 programmes, 10,000 guide channels, and 64 MiB
  serialized snapshot.
