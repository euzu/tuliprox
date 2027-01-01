//! MCP tool catalog: the static built-in table plus, when switched on, the
//! plugin functions (plan §7 *Plugin functions as MCP tools*).
//!
//! Every tool is a thin adapter over one `/api/v1` REST route, so
//! authentication, permissions and validation stay in the existing router.

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum McpToolKind {
    Read,
    Write,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum McpToolMethod {
    Get,
    Post,
    Delete,
}

impl McpToolMethod {
    pub(super) const fn as_http(self) -> axum::http::Method {
        match self {
            Self::Get => axum::http::Method::GET,
            Self::Post => axum::http::Method::POST,
            Self::Delete => axum::http::Method::DELETE,
        }
    }
}

/// Intended audience of an MCP tool: admin tools for operator assistants, player tools for playlist API users.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum McpAudience {
    Admin,
    Player,
}

/// Feature gate for player tools derived from live player capabilities and permissions.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum PlayerToolFeature {
    SourceSwitch,
    Joinable,
    RecordingRead,
    RecordingWrite,
}

pub(super) struct McpTool {
    pub name: &'static str,
    pub description: &'static str,
    /// JSON schema (object) describing the arguments. Declared properties are
    /// the only accepted arguments; `{param}` placeholders in `path` are
    /// filled from them, the rest goes to the query string (GET) or the JSON
    /// body (POST).
    pub input_schema: &'static str,
    pub method: McpToolMethod,
    /// Route below `{web_ui_path}/api/v1`.
    pub path: &'static str,
    pub kind: McpToolKind,
    pub audience: McpAudience,
    pub feature: Option<PlayerToolFeature>,
    /// Scrub secrets from the JSON result before it leaves the server.
    pub redact_secrets: bool,
    /// `destructiveHint` of a write tool.
    pub destructive: bool,
    /// Internal snapshot dispatch without an HTTP request.
    pub is_internal: bool,
}

impl McpTool {
    pub(super) fn schema(&self) -> serde_json::Value {
        serde_json::from_str(self.input_schema).unwrap_or_else(|_| serde_json::json!({ "type": "object" }))
    }
}

/// `output` property shared by the two target EPG tools.
macro_rules! epg_output_property {
    () => {
        r#""output":{"type":"string","enum":["xtream","m3u"],"description":"Which output EPG database to read. Default: the first output of the target that has an EPG database."},"#
    };
}

/// One overridable item field of an override patch: a tagged operation object
/// `{"op":"set","value":…}`, `{"op":"clear"}` or `{"op":"reset"}` instead
/// of a bare value, mirroring `OverrideFieldOp` on the wire. The description
/// comes first so a nested field never looks like a top-level property
/// declaration (see `every_schema_is_strict_with_unique_names_and_enums`).
macro_rules! override_field_property {
    ($name:literal, $type:literal, $doc:literal) => {
        concat!(
            r#"""#, $name, r#"":{"description":""#, $doc,
            r#"","type":"object","properties":{"op":{"type":"string","enum":["set","clear","reset"],"description":"set = store value and use it at the target, clear = hide the provider value, reset = drop this override and use the provider value again."},"value":{"type":"#, $type, r#","description":"New value; only with op set."}},"required":["op"],"additionalProperties":false},"#
        )
    };
}

/// Shared schema for batch file changes (`create`, `save`, `rename`, `delete`).
macro_rules! config_file_changes_schema {
    () => {
        concat!(
            r#"{"type":"object","properties":{"#,
            r#""changes":{"type":"array","minItems":1,"maxItems":50,"description":"Ordered file operations (1 to 50). A file may appear at most once per request. Moving an id or template between files is a save of both files (or create plus save) in one call.","items":{"type":"object","properties":{"#,
            r#""op":{"description":"Operation: create (new file, requires text), save (update existing file, requires text and hash), rename (rename existing file, requires to and hash), delete (remove existing file, requires hash).","type":"string","enum":["create","save","rename","delete"]},"#,
            r#""name":{"description":"Relative path using `/` separators, ending in .yml or .yaml, at most 200 bytes and 140 for the last segment, no segment that starts with `.` or ends in `~` or `.swp`, no `..`, no backslash.","type":"string"},"#,
            r#""text":{"description":"Full raw YAML file content (with op create or save).","type":"string"},"#,
            r#""hash":{"description":"Current blake3 hex hash of the file (with op save, rename, or delete). 409 is returned when the file changed.","type":"string"},"#,
            r#""to":{"description":"Target relative path using `/` separators (with op rename).","type":"string"}"#,
            r#"},"required":["op","name"],"additionalProperties":false}},"#,
            r#""dry_run":{"type":"boolean","description":"When true, validate the resulting set and check hashes without writing, backing up, or reloading; returns the projected file list in merge order. Default: false."}"#,
            r#"},"required":["changes"],"additionalProperties":false}"#,
        )
    };
}

const NO_ARGUMENTS: &str = r#"{"type":"object","properties":{},"additionalProperties":false}"#;

/// The one optional argument of the two config file list tools: read a single file by name.
const CONFIG_FILE_LIST_SCHEMA: &str = r#"{"type":"object","properties":{"name":{"type":"string","description":"Read only this one file, by the name an earlier list returned. Without a name, list all files."}},"additionalProperties":false}"#;

pub(super) static MCP_TOOLS: &[McpTool] = &[
    McpTool {
        name: "get_status",
        description: "Server status: version, uptime, active users and connections, provider connection usage and cache size.",
        input_schema: NO_ARGUMENTS,
        method: McpToolMethod::Get,
        path: "/status",
        kind: McpToolKind::Read,
        redact_secrets: false,
        destructive: false,
        audience: McpAudience::Admin,
        feature: None,
        is_internal: false,
    },
    McpTool {
        name: "list_active_streams",
        description: "Currently active client streams with user, channel, provider, address and duration.",
        input_schema: NO_ARGUMENTS,
        method: McpToolMethod::Get,
        path: "/streams",
        kind: McpToolKind::Read,
        redact_secrets: false,
        destructive: false,
        audience: McpAudience::Admin,
        feature: None,
        is_internal: false,
    },
    McpTool {
        name: "get_config",
        description: "Effective configuration (config.yml, sources and api-proxy) as visible to the caller's permissions; secrets are redacted and the api-proxy user list is reduced to per-target counts. Large; prefer the narrower tools.",
        input_schema: NO_ARGUMENTS,
        method: McpToolMethod::Get,
        path: "/config",
        kind: McpToolKind::Read,
        redact_secrets: true,
        destructive: false,
        audience: McpAudience::Admin,
        feature: None,
        is_internal: false,
    },
    McpTool {
        name: "get_playlist_update_status",
        description: "Per input and cluster: last playlist update time, item counts and update state.",
        input_schema: NO_ARGUMENTS,
        method: McpToolMethod::Get,
        path: "/playlist/update/status",
        kind: McpToolKind::Read,
        redact_secrets: false,
        destructive: false,
        audience: McpAudience::Admin,
        feature: None,
        is_internal: false,
    },
    McpTool {
        name: "query_stream_history",
        description: "Paged stream history sessions. Requires reverse_proxy.stream_history to be enabled.",
        input_schema: r#"{"type":"object","properties":{"from":{"type":"string","description":"Start date (YYYY-MM-DD) or datetime."},"to":{"type":"string","description":"End date (YYYY-MM-DD) or datetime."},"page":{"type":"integer","minimum":1},"page_size":{"type":"integer","enum":[25,50,100,200]},"search":{"type":"string"},"search_mode":{"type":"string","enum":["text","regex"]},"search_field":{"type":"array","description":"Restrict the search to these record fields; all fields when omitted.","items":{"type":"string","enum":["event_ts_utc","event_type","title","group","api_username","provider_name","provider_id","bytes_sent","first_byte_latency_ms","user_agent","item_type","container","disconnect_reason","source_addr","country","cluster"]}}},"additionalProperties":false}"#,
        method: McpToolMethod::Get,
        path: "/stream-history",
        kind: McpToolKind::Read,
        redact_secrets: false,
        destructive: false,
        audience: McpAudience::Admin,
        feature: None,
        is_internal: false,
    },
    McpTool {
        name: "get_stream_history_summary",
        description: "Per provider summary of stream history (sessions, disconnects, bytes, latency). Requires reverse_proxy.stream_history to be enabled.",
        input_schema: r#"{"type":"object","properties":{"from":{"type":"string","description":"Start date (YYYY-MM-DD) or datetime."},"to":{"type":"string","description":"End date (YYYY-MM-DD) or datetime."},"provider_name":{"type":"string"},"input_name":{"type":"string"},"api_username":{"type":"string"},"item_type":{"type":"string"},"event_type":{"type":"string"}},"additionalProperties":false}"#,
        method: McpToolMethod::Get,
        path: "/stream-history/summary",
        kind: McpToolKind::Read,
        redact_secrets: false,
        destructive: false,
        audience: McpAudience::Admin,
        feature: None,
        is_internal: false,
    },
    McpTool {
        name: "get_hls_origin_telemetry",
        description: "Shared HLS origin transfer quality per input (network time, first byte, throughput, availability) from existing fetches, with sample coverage and freshness. Transfer-quality values are null when unmeasured or stale (older than freshness_secs); availability values such as success_ratio are not nulled by freshness, so check availability.last_sample_age_ms before trusting them. Requires reverse_proxy.hls_origin_telemetry to be enabled.",
        input_schema: NO_ARGUMENTS,
        method: McpToolMethod::Get,
        path: "/hls/origin-telemetry",
        kind: McpToolKind::Read,
        redact_secrets: false,
        destructive: false,
        audience: McpAudience::Admin,
        feature: None,
        is_internal: false,
    },
    McpTool {
        name: "list_qos_snapshots",
        description: "Stream quality-of-service snapshots, worst first. Requires qos_aggregation to be enabled.",
        input_schema: r#"{"type":"object","properties":{"limit":{"type":"integer","minimum":1},"stream_identity_key":{"type":"string"},"input_name":{"type":"string"},"provider_name":{"type":"string"},"item_type":{"type":"string"},"target_name":{"type":"string"}},"additionalProperties":false}"#,
        method: McpToolMethod::Get,
        path: "/qos-snapshots",
        kind: McpToolKind::Read,
        redact_secrets: false,
        destructive: false,
        audience: McpAudience::Admin,
        feature: None,
        is_internal: false,
    },
    McpTool {
        name: "get_qos_snapshot",
        description: "One quality-of-service snapshot by stream identity key. Requires qos_aggregation to be enabled.",
        input_schema: r#"{"type":"object","properties":{"stream_identity_key":{"type":"string"}},"required":["stream_identity_key"],"additionalProperties":false}"#,
        method: McpToolMethod::Get,
        path: "/qos-snapshots/{stream_identity_key}",
        kind: McpToolKind::Read,
        redact_secrets: false,
        destructive: false,
        audience: McpAudience::Admin,
        feature: None,
        is_internal: false,
    },
    McpTool {
        name: "get_event_stats",
        description: "Event bus diagnostics: emitted event counts and recent events with delivery outcome.",
        input_schema: NO_ARGUMENTS,
        method: McpToolMethod::Get,
        path: "/events/stats",
        kind: McpToolKind::Read,
        redact_secrets: false,
        destructive: false,
        audience: McpAudience::Admin,
        feature: None,
        is_internal: false,
    },
    McpTool {
        name: "get_ip_info",
        description: "Public IPv4/IPv6 address of the server as seen by the configured ipcheck service.",
        input_schema: NO_ARGUMENTS,
        method: McpToolMethod::Get,
        path: "/ipinfo",
        kind: McpToolKind::Read,
        redact_secrets: false,
        destructive: false,
        audience: McpAudience::Admin,
        feature: None,
        is_internal: false,
    },
    McpTool {
        name: "list_playlist_sources",
        description: "Start here for playlist questions. Lists the playlist sources whose stored data can be read: targets (by name, with their outputs xtream/m3u and per-output EPG availability) and inputs (by name, with input_type and the clusters they hold; media-server inputs report video and series). Use the returned names as the `target` or `input` argument of query_playlist_items, as `input` of the media-server tools and as `target` of the EPG tools. Reads stored data only. Small response, no credentials, no URLs.",
        input_schema: NO_ARGUMENTS,
        method: McpToolMethod::Get,
        path: "/playlist/sources",
        kind: McpToolKind::Read,
        redact_secrets: true,
        destructive: false,
        audience: McpAudience::Admin,
        feature: None,
        is_internal: false,
    },
    McpTool {
        name: "query_playlist_items",
        description: "Read the stored playlist records of ONE target or ONE input (give exactly one of `target`/`input`, addressed by NAME; call list_playlist_sources first) for one `cluster`, with substring search, group filter, EPG-match filter, field projection and paging. Returns {source, cluster, total_matched, skipped_records, offset, limit, returned, has_more, items}. total_matched counts all records matching the filter (not just this page); continue with offset += returned while has_more is true. skipped_records is the number of stored records that could not be read: when it is greater than 0 they are missing from the listing and from total_matched, and a `note` says so. limit defaults to 50 and is clamped to 500 (the applied value is echoed and limit_clamped is true). Only stored data is read, no provider traffic is triggered; media-server inputs (plex, emby, jellyfin, silo) are read from their stored catalog (video = movies, series = series without episode rows); inputs without a stored database (e.g. stalker) answer an error. The provider `url` of a record is never returned. `fields: override_id` returns the id the override tools take for an item (equal to provider_id for most items; for M3U items without a numeric id a urlhash-v1:… value), and search_field override_id finds an item by exactly that id. `epg_status` works for targets only and answers an error for inputs or targets without an EPG database.",
        input_schema: concat!(
            r#"{"type":"object","properties":{"#,
            r#""target":{"type":"string","description":"Target name (from list_playlist_sources). Exactly one of `target` or `input` is required."},"#,
            r#""input":{"type":"string","description":"Input name (from list_playlist_sources). Exactly one of `target` or `input` is required."},"#,
            r#""cluster":{"type":"string","enum":["live","video","series"],"description":"Record cluster to read: live = live channels, video = VOD movies, series = series (episodes are not listed individually)."},"#,
            r#""offset":{"type":"integer","minimum":0,"description":"Number of matching records to skip. Default 0."},"#,
            r#""limit":{"type":"integer","minimum":1,"maximum":500,"description":"Maximum records per page. Default 50, values above 500 are clamped to 500."},"#,
            r#""search":{"type":"string","description":"Case-insensitive substring filter applied to the `search_field` fields. Empty means no filter."},"#,
            r#""search_field":{"type":"array","uniqueItems":true,"description":"Record fields the `search` text is matched against (any of them may match). Default: name, title, group. epg_channel_id, provider_id and input_name are matched as text too; override_id must match the whole id (exact, not a substring).","items":{"type":"string","enum":["name","title","group","epg_channel_id","provider_id","override_id","input_name"]}},"#,
            r#""group":{"type":"string","description":"Exact group (category) name; combined with `search` by AND."},"#,
            r#""fields":{"type":"array","uniqueItems":true,"description":"Record fields to return per item. Default: virtual_id, provider_id, name, title, group, item_type, cluster, epg_channel_id, category_id, channel_no. Meaning: virtual_id = id of the item in tuliprox; provider_id = id at the provider; override_id = id used as the key in the override files (what get_override_item, save_overrides and discard_overrides take; computed only when requested, equals provider_id for most items, for M3U items without a numeric id it is a urlhash-v1:… value); name = channel/stream name; title = display title; group = group (category) name; item_type = live, video, series, ...; cluster = live, video or series; epg_channel_id = EPG id assigned to the item; category_id = provider category id; channel_no = channel number; logo = logo image reference; logo_small = small logo reference; parent_code = parent control code; rec = recording/catch-up flag; input_name = name of the originating input; input_stream_id = stream id inside the originating input; source_ordinal = position within the source playlist; additional_properties = provider specific extra properties (URL-like members removed; can be large); epg_status = EPG match result (missing_id, unmatched or matched; targets only).","items":{"type":"string","enum":["virtual_id","provider_id","override_id","name","title","group","item_type","cluster","epg_channel_id","category_id","channel_no","logo","logo_small","parent_code","rec","input_name","input_stream_id","source_ordinal","additional_properties","epg_status"]}},"#,
            r#""epg_status":{"type":"array","uniqueItems":true,"description":"Targets only. Keep only items whose EPG match is one of these (OR): missing_id = item has no epg_channel_id; unmatched = epg_channel_id is set but absent from the target EPG database (EPG problem); matched = epg_channel_id exists in the target EPG database.","items":{"type":"string","enum":["missing_id","unmatched","matched"]}}"#,
            r#"},"required":["cluster"],"additionalProperties":false}"#
        ),
        method: McpToolMethod::Get,
        path: "/playlist/items",
        kind: McpToolKind::Read,
        redact_secrets: true,
        destructive: false,
        audience: McpAudience::Admin,
        feature: None,
        is_internal: false,
    },
    McpTool {
        name: "list_media_server_libraries",
        description: "Libraries of ONE media-server input (plex, emby, jellyfin or silo; name from list_playlist_sources). Unlike the playlist tools this contacts the configured media server with two sequential calls, each with a 15 second bound (total up to ~30 seconds). Returns [{id, name, kind, selected}] where kind is movies, tvshows or unsupported and selected marks the libraries the input imports. An unknown input answers 404, an input that is not a media server 400, an unreachable or rejecting server 502.",
        input_schema: r#"{"type":"object","properties":{"input":{"type":"string","description":"Media-server input name (from list_playlist_sources)."}},"required":["input"],"additionalProperties":false}"#,
        method: McpToolMethod::Get,
        path: "/media-server/{input}/libraries",
        kind: McpToolKind::Read,
        redact_secrets: false,
        destructive: false,
        audience: McpAudience::Admin,
        feature: None,
        is_internal: false,
    },
    McpTool {
        name: "get_media_server_status",
        description: "Connection check for ONE media-server input (plex, emby, jellyfin or silo; name from list_playlist_sources). Unlike the playlist tools this contacts the configured media server once, with a 15 second bound, and answers {kind, server_id, name, version, reachable: true}. A failure answers an error with the redacted media-server kind and detail; no token, password or URL is returned.",
        input_schema: r#"{"type":"object","properties":{"input":{"type":"string","description":"Media-server input name (from list_playlist_sources)."}},"required":["input"],"additionalProperties":false}"#,
        method: McpToolMethod::Get,
        path: "/media-server/{input}/status",
        kind: McpToolKind::Read,
        redact_secrets: false,
        destructive: false,
        audience: McpAudience::Admin,
        feature: None,
        is_internal: false,
    },
    McpTool {
        name: "refresh_media_server_input",
        description: "Queue a playlist update for ONE media-server input (plex, emby, jellyfin or silo; name from list_playlist_sources). action normal reuses a valid cached catalog when possible, refresh bypasses the cache and fetches from the server. Answers 202 with a run id (an identical waiting update is reused); 409 when the update queue is full, 429 when this caller already has its share waiting. Only queues the update: no server traffic happens during this call, and progress is read with get_playlist_update_status.",
        input_schema: r#"{"type":"object","properties":{"input":{"type":"string","description":"Media-server input name (from list_playlist_sources)."},"action":{"type":"string","enum":["normal","refresh"],"description":"normal = reuse a valid cached catalog when possible; refresh = bypass the cache and fetch from the media server."}},"required":["input","action"],"additionalProperties":false}"#,
        method: McpToolMethod::Post,
        path: "/media-server/{input}/refresh",
        kind: McpToolKind::Write,
        redact_secrets: false,
        destructive: false,
        audience: McpAudience::Admin,
        feature: None,
        is_internal: false,
    },
    McpTool {
        name: "query_target_epg_channels",
        description: "Inspect the processed EPG of ONE target (addressed by NAME; call list_playlist_sources first) to find EPG problems. Lists EPG channels with {id, title, has_icon, programme_count, first_start, last_stop, covers_now, referenced_by_playlist}; no raw programmes. Filter with `issue` (OR when several): no_programmes, expired, not_current, no_title, unreferenced = no playlist item of the target uses this EPG id. Returns {target, output, total_matched, skipped_playlist_records, offset, limit, returned, has_more, channels}; continue with offset += returned while has_more is true. skipped_playlist_records is the number of stored playlist records that could not be read: when it is greater than 0, referenced_by_playlist and the unreferenced filter may be wrong for channels used only by those records, and a `note` says so. limit defaults to 50 and is clamped to 500. A `note` also explains an empty result when the target has no EPG-capable output or no EPG database yet (0 then does NOT mean healthy). Use get_target_epg_channel to look at the programmes of one channel.",
        input_schema: concat!(
            r#"{"type":"object","properties":{"#,
            r#""target":{"type":"string","description":"Target name (from list_playlist_sources)."},"#,
            epg_output_property!(),
            r#""offset":{"type":"integer","minimum":0,"description":"Number of matching channels to skip. Default 0."},"#,
            r#""limit":{"type":"integer","minimum":1,"maximum":500,"description":"Maximum channels per page. Default 50, values above 500 are clamped to 500."},"#,
            r#""search":{"type":"string","description":"Case-insensitive substring filter on the EPG channel id and title."},"#,
            r#""issue":{"type":"array","uniqueItems":true,"description":"Keep only channels with one of these issues (OR): no_programmes = channel has no programmes; expired = last programme ended in the past; not_current = no programme covers the current time; no_title = channel has no title; unreferenced = no playlist item of the target maps to this EPG id.","items":{"type":"string","enum":["no_programmes","expired","not_current","no_title","unreferenced"]}}"#,
            r#"},"required":["target"],"additionalProperties":false}"#
        ),
        method: McpToolMethod::Get,
        path: "/playlist/epg/channels",
        kind: McpToolKind::Read,
        redact_secrets: true,
        destructive: false,
        audience: McpAudience::Admin,
        feature: None,
        is_internal: false,
    },
    McpTool {
        name: "get_target_epg_channel",
        description: "Programmes of ONE EPG channel of a target (by NAME; call list_playlist_sources first), for debugging EPG data. `channel_id` is the exact EPG channel id as returned by query_target_epg_channels or as epg_channel_id of a playlist item (it is canonicalized like the XMLTV output). Returns the channel metadata and programmes {start, stop, title, desc, categories, is_live, is_new} inside the window `from`..`to` (default now to now+24h), plus total_in_window and truncated (true when more programmes exist than `limit`). desc is truncated to 500 characters. Timestamps are RFC 3339 UTC.",
        input_schema: concat!(
            r#"{"type":"object","properties":{"#,
            r#""target":{"type":"string","description":"Target name (from list_playlist_sources)."},"#,
            epg_output_property!(),
            r#""channel_id":{"type":"string","description":"EPG channel id (from query_target_epg_channels or an item's epg_channel_id)."},"#,
            r#""from":{"type":"string","description":"Window start, RFC 3339 (e.g. 2026-10-23T18:00:00Z). Default: now."},"#,
            r#""to":{"type":"string","description":"Window end, RFC 3339. Default: now + 24 hours."},"#,
            r#""limit":{"type":"integer","minimum":1,"maximum":1000,"description":"Maximum programmes returned. Default 100, values above 1000 are clamped to 1000."}"#,
            r#"},"required":["target","channel_id"],"additionalProperties":false}"#
        ),
        method: McpToolMethod::Get,
        path: "/playlist/epg/channel",
        kind: McpToolKind::Read,
        redact_secrets: true,
        destructive: false,
        audience: McpAudience::Admin,
        feature: None,
        is_internal: false,
    },
    McpTool {
        name: "get_overrides",
        description: "Read ONE override file with its current `revision`. Scope `input` (name = input name) holds the overrides of an input's items for every target that uses the input; scope `target` (name = target name) holds the overrides of one target only. Both names come from list_playlist_sources. Returns {revision, entries: [{input, kind, id, hint, fields}], field_errors, parse_error, schema_error}: `fields` are the stored field deltas of an entry, a null value meaning the field is cleared; `parse_error`/`schema_error` mean the file cannot be patched at all. The ids are the ones save_overrides and discard_overrides take (find them with query_playlist_items, fields: override_id); what one item looks like across provider, input override, target override and processed target record is answered by get_override_item. Send this `revision` back as `base_revision` of the next write.",
        input_schema: concat!(
            r#"{"type":"object","properties":{"#,
            r#""scope":{"type":"string","enum":["input","target"],"description":"Which override file to read: input = the overrides of an input, applied in every target that uses the input; target = the overrides of one target."},"#,
            r#""name":{"type":"string","description":"Input name when scope is input, target name when scope is target (from list_playlist_sources)."}"#,
            r#"},"required":["scope","name"],"additionalProperties":false}"#
        ),
        method: McpToolMethod::Get,
        path: "/playlist/overrides",
        kind: McpToolKind::Read,
        redact_secrets: true,
        destructive: false,
        audience: McpAudience::Admin,
        feature: None,
        is_internal: false,
    },
    McpTool {
        name: "get_override_item",
        description: "Explain ONE item of an input: the raw provider record (`provider`), the deltas of the input's override file (`input_override`), the deltas of the override file of one target (`target_override`, needs `target_id`) and the record that target processed (`processed`), plus pending_per_target = [(target, pending)] telling which affected targets have not run a playlist update since the last override change, and `ambiguous` = the override key matches more than one item of the input (then edits by that id are unsafe). Use it before saving to see which layer a value comes from. `input` is an input name (from list_playlist_sources), `id` is its override_id from query_playlist_items (fields: override_id) or from get_overrides.",
        input_schema: concat!(
            r#"{"type":"object","properties":{"#,
            r#""input":{"type":"string","description":"Input name (from list_playlist_sources)."},"#,
            r#""kind":{"type":"string","enum":["live","vod","series"],"description":"Item kind of the override key: live = live channel, vod = movie, series = series."},"#,
            r#""id":{"type":"string","description":"Override id of the item: its override_id from query_playlist_items (fields: override_id)."},"#,
            r#""target_id":{"type":"integer","minimum":0,"description":"Numeric target id (from list_playlist_sources) to also report its override entry and its processed record. Omit to inspect the input alone."}"#,
            r#"},"required":["input","kind","id"],"additionalProperties":false}"#
        ),
        method: McpToolMethod::Get,
        path: "/playlist/overrides/item",
        kind: McpToolKind::Read,
        redact_secrets: true,
        destructive: false,
        audience: McpAudience::Admin,
        feature: None,
        is_internal: false,
    },
    McpTool {
        name: "list_override_orphans",
        description: "Cleanup view of ONE input (by NAME, from list_playlist_sources): returns {input, entries: [{scope, file, input, kind, id, hint, state}], orphaned_files: [{scope, name, revision}]}. state = active (the item exists in the stored input inventory), orphaned (the input loaded successfully and no longer contains the item) or unknown (no reliable stored inventory, so nothing can be said — never trust an edit to stay effective). orphaned_files are override files whose input or target name is no longer configured, e.g. after a rename; remove them with discard_overrides using the returned scope, name and revision. Only reads stored data; no provider is contacted.",
        input_schema: r#"{"type":"object","properties":{"input":{"type":"string","description":"Input name (from list_playlist_sources) whose override entries and files are checked."}},"required":["input"],"additionalProperties":false}"#,
        method: McpToolMethod::Get,
        path: "/playlist/overrides/orphans",
        kind: McpToolKind::Read,
        redact_secrets: true,
        destructive: false,
        audience: McpAudience::Admin,
        feature: None,
        is_internal: false,
    },
    McpTool {
        name: "search_epg_ids",
        description: "Find EPG channel ids for an item's epg_channel_id override. Give exactly one of `target_id` (searches that target's processed EPG database) or `input` (searches the stored EPG cache of that input); `q` is required. A prefix match ranks above a substring match; both the channel id and its display name are searched. Returns [{id, display_name}], at most `limit` entries. Only stored EPG data is searched, no provider is contacted, and a target or input without stored EPG data returns an empty list (not an error).",
        input_schema: concat!(
            r#"{"type":"object","properties":{"#,
            r#""q":{"type":"string","description":"Text to look for in the EPG channel id and display name; prefix matches rank first."},"#,
            r#""target_id":{"type":"integer","minimum":0,"description":"Numeric target id (from list_playlist_sources) whose EPG database is searched. Exactly one of target_id or input."},"#,
            r#""input":{"type":"string","description":"Input name (from list_playlist_sources) whose cached EPG channels are searched. Exactly one of target_id or input."},"#,
            r#""limit":{"type":"integer","minimum":1,"maximum":50,"description":"Maximum candidates returned. Default 20, values above 50 are clamped to 50."}"#,
            r#"},"required":["q"],"additionalProperties":false}"#
        ),
        method: McpToolMethod::Get,
        path: "/playlist/epg/search",
        kind: McpToolKind::Read,
        redact_secrets: false,
        destructive: false,
        audience: McpAudience::Admin,
        feature: None,
        is_internal: false,
    },
    McpTool {
        name: "list_jobs",
        description: "The background job queue: per lane (playlist_update, library_scan, geoip_update, imdb_ratings_update, plugin_task, alias_account_check) the waiting jobs in start order with their position, the running jobs, recent history newest first, the lane settings and its metrics (counts, queue depth, wait/run avg and p95, success rate). Only lanes the caller may read are listed. Use the job id from update_playlists (its run id) with get_job to follow one job.",
        input_schema: NO_ARGUMENTS,
        method: McpToolMethod::Get,
        path: "/jobs",
        kind: McpToolKind::Read,
        redact_secrets: false,
        destructive: false,
        audience: McpAudience::Admin,
        feature: None,
        is_internal: false,
    },
    McpTool {
        name: "get_job",
        description: "One background job, waiting, running or recently finished: state (queued, running, succeeded, partial, failed, cancelled, expired), position while waiting, wait and run times, error and result. 404 for an unknown id or a lane the caller may not read.",
        input_schema: r#"{"type":"object","properties":{"lane":{"type":"string","enum":["playlist_update","library_scan","geoip_update","imdb_ratings_update","plugin_task","alias_account_check"],"description":"The job's lane."},"id":{"type":"string","description":"Job id; for a playlist update its run id."}},"required":["lane","id"],"additionalProperties":false}"#,
        method: McpToolMethod::Get,
        path: "/jobs/{lane}/{id}",
        kind: McpToolKind::Read,
        redact_secrets: false,
        destructive: false,
        audience: McpAudience::Admin,
        feature: None,
        is_internal: false,
    },
    McpTool {
        name: "cancel_job",
        description: "Cancel a waiting background job, or ask a running one to stop. Answers the job as it is now: a waiting job comes back cancelled; a running one comes back with cancel_requested true and finishes later (follow it with get_job). 409 when the job already finished or cannot be stopped while it runs (library scans and GeoIP/IMDb downloads).",
        input_schema: r#"{"type":"object","properties":{"lane":{"type":"string","enum":["playlist_update","library_scan","geoip_update","imdb_ratings_update","plugin_task","alias_account_check"],"description":"The job's lane."},"id":{"type":"string","description":"Job id from list_jobs."}},"required":["lane","id"],"additionalProperties":false}"#,
        method: McpToolMethod::Delete,
        path: "/jobs/{lane}/{id}",
        kind: McpToolKind::Write,
        redact_secrets: false,
        destructive: true,
        audience: McpAudience::Admin,
        feature: None,
        is_internal: false,
    },
    McpTool {
        name: "promote_job",
        description: "Move a waiting background job to the front of its lane's queue. Answers the job with its new position; 409 when it is not waiting.",
        input_schema: r#"{"type":"object","properties":{"lane":{"type":"string","enum":["playlist_update","library_scan","geoip_update","imdb_ratings_update","plugin_task","alias_account_check"],"description":"The job's lane."},"id":{"type":"string","description":"Job id from list_jobs."}},"required":["lane","id"],"additionalProperties":false}"#,
        method: McpToolMethod::Post,
        path: "/jobs/{lane}/{id}/promote",
        kind: McpToolKind::Write,
        redact_secrets: false,
        destructive: false,
        audience: McpAudience::Admin,
        feature: None,
        is_internal: false,
    },
    McpTool {
        name: "pause_job_lane",
        description: "Pause one lane of the background job queue: running jobs finish, waiting and new ones stay queued until resume_job_lane. The pause survives a restart. list_jobs shows it as `paused`.",
        input_schema: r#"{"type":"object","properties":{"lane":{"type":"string","enum":["playlist_update","library_scan","geoip_update","imdb_ratings_update","plugin_task","alias_account_check"],"description":"The lane."}},"required":["lane"],"additionalProperties":false}"#,
        method: McpToolMethod::Post,
        path: "/jobs/{lane}/pause",
        kind: McpToolKind::Write,
        redact_secrets: false,
        destructive: false,
        audience: McpAudience::Admin,
        feature: None,
        is_internal: false,
    },
    McpTool {
        name: "resume_job_lane",
        description: "Resume a paused lane of the background job queue; its waiting jobs start again.",
        input_schema: r#"{"type":"object","properties":{"lane":{"type":"string","enum":["playlist_update","library_scan","geoip_update","imdb_ratings_update","plugin_task","alias_account_check"],"description":"The lane."}},"required":["lane"],"additionalProperties":false}"#,
        method: McpToolMethod::Post,
        path: "/jobs/{lane}/resume",
        kind: McpToolKind::Write,
        redact_secrets: false,
        destructive: false,
        audience: McpAudience::Admin,
        feature: None,
        is_internal: false,
    },
    McpTool {
        name: "update_playlists",
        description: "Queue a playlist update. Answers 202 with a run id; an identical update that is still waiting is reused and its run id returned. 409 means the update queue is full and 429 that this caller already has its share waiting; both carry retry_after_secs.",
        input_schema: r#"{"type":"object","properties":{"targets":{"type":"array","items":{"type":"string"},"description":"Target names to update. Omit or leave empty to update all targets."}},"additionalProperties":false}"#,
        method: McpToolMethod::Post,
        path: "/playlist/update",
        kind: McpToolKind::Write,
        redact_secrets: false,
        destructive: false,
        audience: McpAudience::Admin,
        feature: None,
        is_internal: false,
    },
    McpTool {
        name: "save_overrides",
        description: "Save manual field overrides for items of ONE input or ONE target. Read the file first with get_overrides and send its `revision` as `base_revision`: the save is rejected with 409 when the file changed in between, so re-read with get_overrides and repeat the change against the new revision (never retry blindly with the old one). Field values are tagged operations, not plain values: {\"op\":\"set\",\"value\":…} stores a value, {\"op\":\"clear\"} hides the provider value (empty field at the target), {\"op\":\"reset\"} removes the override and falls back to the provider value; an omitted field stays untouched. `id` is its override_id from query_playlist_items (fields: override_id) — a wrong or ambiguous id silently writes an override nothing matches, so verify with get_override_item. In scope target every patch names its `input`; in scope input the file itself belongs to the input, so `input` is optional and must match. A 422 lists field errors (field not allowed for the item kind, clear of name/title/group, invalid url/date/rating/channel number); a 400 means an empty patch list, a duplicate patch or a missing input. Answers {revision}: use it as the `base_revision` of the next write. Saved overrides apply on the next playlist update (update_playlists) — nothing changes in the served playlists before that.",
        input_schema: concat!(
            r#"{"type":"object","properties":{"#,
            r#""scope":{"type":"string","enum":["input","target"],"description":"Which override file to patch: input = the overrides of an input, applied in every target that uses the input; target = the overrides of one target."},"#,
            r#""name":{"type":"string","description":"Input name when scope is input, target name when scope is target (from list_playlist_sources)."},"#,
            r#""base_revision":{"type":"string","description":"`revision` of the file as read with get_overrides. A stale revision answers 409 and changes nothing; re-read and repeat."},"#,
            r#""patches":{"type":"array","minItems":1,"description":"One entry per item to change; a duplicate (input, kind, id) triple is rejected.","items":{"type":"object","properties":{"#,
            r#""input":{"description":"Parent input name of the item. Required in scope target; in scope input optional, but a different input is rejected.","type":"string"},"#,
            r#""kind":{"description":"Item kind of the entry: live = live channel, vod = movie, series = series.","type":"string","enum":["live","vod","series"]},"#,
            r#""id":{"description":"Override id of the item: its override_id from query_playlist_items (fields: override_id).","type":"string"},"#,
            r#""hint":{"description":"Informational \"<group> / <title>\" recorded with the entry; only used when the raw input item cannot be found. Normally omit it.","type":"string"},"#,
            r#""patch":{"type":"object","description":"Field deltas of the item. Every field is a tagged operation: {\"op\":\"set\",\"value\":…}, {\"op\":\"clear\"} or {\"op\":\"reset\"}; an omitted field is left as stored.","properties":{"#,
            override_field_property!("name", "\"string\"", "Item name (channel, movie or series). All item kinds. Set only, non-empty and without leading or trailing spaces; clear is rejected."),
            override_field_property!("title", "\"string\"", "Display title. All item kinds. Set only, non-empty and without leading or trailing spaces; clear is rejected."),
            override_field_property!("group", "\"string\"", "Group (category) name. All item kinds. Set only, non-empty and without leading or trailing spaces; clear is rejected."),
            override_field_property!("chno", "\"integer\"", "Channel number, 1 to 999999. Live items only."),
            override_field_property!("epg_channel_id", "\"string\"", "EPG channel id of the item, non-empty. Live items only. Find it with search_epg_ids."),
            override_field_property!("logo", "\"string\"", "Logo URL, http or https with a host. All item kinds."),
            override_field_property!("logo_small", "\"string\"", "Small logo URL, http or https with a host. Live items only."),
            override_field_property!("parent_code", "\"string\"", "Parent control code (catch-up parent) of the channel. Live items only."),
            override_field_property!("audio_track", "\"string\"", "Audio track. Live items only."),
            override_field_property!("time_shift", "\"string\"", "Time shift of the channel. Live items only."),
            override_field_property!("rec", "\"string\"", "Recording / catch-up flag of the channel. Live items only."),
            override_field_property!("tmdb", "\"integer\"", "TMDB id, 1 or greater. Video and series only."),
            override_field_property!("plot", "\"string\"", "Plot / description. Video and series only."),
            override_field_property!("genre", "\"string\"", "Genre. Video and series only."),
            override_field_property!("cast", "\"string\"", "Cast. Video and series only."),
            override_field_property!("director", "\"string\"", "Director. Video and series only."),
            override_field_property!("release_date", "\"string\"", "Release date as YYYY-MM-DD. Video and series only."),
            override_field_property!("rating", "\"number\"", "Rating between 0 and 10. Video and series only."),
            r#""remove_unknown":{"description":"Unknown keys (e.g. typos written by hand) stored in this override entry that should be removed. get_overrides reports them as field errors.","type":"array","items":{"type":"string"}}"#,
            r#"},"additionalProperties":false}"#,
            r#"},"required":["kind","id","patch"],"additionalProperties":false}}"#,
            r#"},"required":["scope","name","base_revision","patches"],"additionalProperties":false}"#
        ),
        method: McpToolMethod::Post,
        path: "/playlist/overrides",
        kind: McpToolKind::Write,
        redact_secrets: false,
        destructive: true,
        audience: McpAudience::Admin,
        feature: None,
        is_internal: false,
    },
    McpTool {
        name: "discard_overrides",
        description: "Remove manual overrides of ONE input or ONE target, so the provider values apply again. Read the file first with get_overrides and send its `revision` as `base_revision`: a stale revision answers 409 and changes nothing (re-read and repeat), because the whole entries are dropped, not patched field by field. With `items` the listed entries are discarded; without `items` the entire override file is deleted, which is how an orphaned file from list_override_orphans is removed (use its scope, name and revision). Entries whose id matches no item can still be discarded by id. Answers {revision} for the next write. The change applies on the next playlist update (update_playlists).",
        input_schema: concat!(
            r#"{"type":"object","properties":{"#,
            r#""scope":{"type":"string","enum":["input","target"],"description":"Which override file to clean up: input = the overrides of an input, target = the overrides of one target."},"#,
            r#""name":{"type":"string","description":"Input name when scope is input, target name when scope is target (from list_playlist_sources, or the name of an orphaned file from list_override_orphans)."},"#,
            r#""base_revision":{"type":"string","description":"`revision` of the file as read with get_overrides. A stale revision answers 409 and changes nothing; re-read and repeat."},"#,
            r#""items":{"type":"array","description":"Entries to remove; a duplicate (input, kind, id) triple or a blank id is rejected. Omit or leave empty to delete the whole override file.","items":{"description":"One entry to remove.","type":"object","properties":{"#,
            r#""input":{"description":"Parent input name of the entry. Required in scope target; in scope input optional, but a different input is rejected.","type":"string"},"#,
            r#""kind":{"description":"Item kind of the entry: live = live channel, vod = movie, series = series.","type":"string","enum":["live","vod","series"]},"#,
            r#""id":{"description":"Override id of the entry: its override_id from query_playlist_items (fields: override_id), or the id from list_override_orphans.","type":"string"}"#,
            r#"},"required":["kind","id"],"additionalProperties":false}}"#,
            r#"},"required":["scope","name","base_revision"],"additionalProperties":false}"#
        ),
        method: McpToolMethod::Post,
        path: "/playlist/overrides/discard",
        kind: McpToolKind::Write,
        redact_secrets: false,
        destructive: true,
        audience: McpAudience::Admin,
        feature: None,
        is_internal: false,
    },
    McpTool {
        name: "list_mapping_files",
        description: "List the mapping files behind mapping_path in load order, each with its raw text and `hash`. change_mapping_files needs this hash for save, rename and delete, and the raw text keeps the comments of an entry that moves to another file. When the texts do not fit the response limit, the answer leaves them out (`texts_omitted` and a `note` say so) and keeps name, hash and mapping_ids; read one file with the `name` argument. A single file over the limit needs a higher `mcp.max_response_bytes` or the REST API.",
        input_schema: CONFIG_FILE_LIST_SCHEMA,
        method: McpToolMethod::Get,
        path: "/config/mapping-files",
        kind: McpToolKind::Read,
        redact_secrets: false,
        destructive: false,
        audience: McpAudience::Admin,
        feature: None,
        is_internal: false,
    },
    McpTool {
        name: "change_mapping_files",
        description: "Create, save, rename, or delete mapping files behind mapping_path in one request (up to 50 changes, undone together when one fails). Validates the complete resulting mapping set before touching disk, checks hashes from list_mapping_files on save/rename/delete (409 on conflict), backs up modified/renamed/deleted files, and reloads mappings once. Moving a mapping id between files is a save of both files (or create plus save) in one call. Create, rename, and delete require mapping_path to be a directory and cannot delete the last remaining file or a symlink. With dry_run true, validates without writing and returns the projected file list in merge order.",
        input_schema: config_file_changes_schema!(),
        method: McpToolMethod::Post,
        path: "/config/mapping-files/changes",
        kind: McpToolKind::Write,
        redact_secrets: false,
        destructive: true,
        audience: McpAudience::Admin,
        feature: None,
        is_internal: false,
    },
    McpTool {
        name: "list_template_files",
        description: "List the template files behind template_path in load order, each with its raw text and `hash`. change_template_files needs this hash for save, rename and delete, and the raw text keeps the comments of an entry that moves to another file. When the texts do not fit the response limit, the answer leaves them out (`texts_omitted` and a `note` say so) and keeps name, hash and template_names; read one file with the `name` argument. A single file over the limit needs a higher `mcp.max_response_bytes` or the REST API.",
        input_schema: CONFIG_FILE_LIST_SCHEMA,
        method: McpToolMethod::Get,
        path: "/config/template-files",
        kind: McpToolKind::Read,
        redact_secrets: false,
        destructive: false,
        audience: McpAudience::Admin,
        feature: None,
        is_internal: false,
    },
    McpTool {
        name: "change_template_files",
        description: "Create, save, rename, or delete template files behind template_path in one request (up to 50 changes, undone together when one fails). Validates the complete resulting template set (plus source.yml, mappings, and api-proxy user filters) before touching disk, checks hashes from list_template_files on save/rename/delete (409 on conflict), backs up modified/renamed/deleted files, and reloads once. Moving a template between files is a save of both files (or create plus save) in one call. Create, rename, and delete require template_path to be a directory and cannot delete the last remaining file or a symlink. With dry_run true, validates without writing and returns the projected file list in merge order.",
        input_schema: config_file_changes_schema!(),
        method: McpToolMethod::Post,
        path: "/config/template-files/changes",
        kind: McpToolKind::Write,
        redact_secrets: false,
        destructive: true,
        audience: McpAudience::Admin,
        feature: None,
        is_internal: false,
    },
    McpTool {
        name: "update_geoip",
        description: "Download and reload the GeoIP database. Requires reverse_proxy.geoip to be enabled.",
        input_schema: NO_ARGUMENTS,
        method: McpToolMethod::Get,
        path: "/geoip/update",
        kind: McpToolKind::Write,
        redact_secrets: false,
        destructive: false,
        audience: McpAudience::Admin,
        feature: None,
        is_internal: false,
    },
    McpTool {
        name: "update_imdb_ratings",
        description: "Download the IMDb ratings dataset and rebuild the ratings table. Requires metadata_update.imdb.enabled. Queued as an imdb_ratings_update job and answered once it finished: {rows}. A request while one is still waiting is folded into it; 409 means the job queue is full. The new ratings apply on the next playlist update (update_playlists).",
        input_schema: NO_ARGUMENTS,
        method: McpToolMethod::Get,
        path: "/imdb/update",
        kind: McpToolKind::Write,
        redact_secrets: false,
        destructive: false,
        audience: McpAudience::Admin,
        feature: None,
        is_internal: false,
    },
    McpTool {
        name: "me_capabilities",
        description: "Discovers effective capabilities and limits of the authenticated playlist user (connection limits, active connections, recording level, quota, and permitted features).",
        input_schema: NO_ARGUMENTS,
        method: McpToolMethod::Get,
        path: "/me/capabilities",
        kind: McpToolKind::Read,
        audience: McpAudience::Player,
        feature: None,
        redact_secrets: false,
        destructive: false,
        is_internal: false,
    },
    McpTool {
        name: "me_search_channels",
        description: "Search live TV channels in the caller's playlist that pass their content filter. Workflow step 1 before checking EPG or scheduling a recording. Filter by query text or exact group. Returns virtual_id, name, group, epg_channel_id, is_group.",
        input_schema: r#"{"type":"object","properties":{"query":{"type":"string","description":"Case-insensitive search query matched against channel name, title, group, or EPG id."},"group":{"type":"string","description":"Exact channel group name to filter by."},"limit":{"type":"integer","description":"Maximum channels to return (default 50, maximum 500)."}},"additionalProperties":false}"#,
        method: McpToolMethod::Get,
        path: "/me/channels",
        kind: McpToolKind::Read,
        audience: McpAudience::Player,
        feature: None,
        redact_secrets: false,
        destructive: false,
        is_internal: false,
    },
    McpTool {
        name: "me_get_epg",
        description: "Get Electronic Programme Guide (EPG) listings for one visible live channel by virtual_id (vid). Workflow step 2 before recording. Times can be provided as unix timestamp seconds (e.g. 1763679600) or ISO-8601 / RFC 3339 strings (e.g. '2026-11-20T22:00:00Z'). Maximum query window is 48 hours. Returns programmes with start/stop times as unix seconds (start_ts, stop_ts) and ISO-8601 strings with the user's timeshift offset applied.",
        input_schema: r#"{"type":"object","properties":{"vid":{"type":"integer","description":"Virtual ID of the channel from me_search_channels."},"from":{"type":"string","description":"Window start as unix timestamp seconds or RFC 3339 / ISO-8601 string. Defaults to now."},"to":{"type":"string","description":"Window end as unix timestamp seconds or RFC 3339 / ISO-8601 string. Maximum 48 hours after from."}},"required":["vid"],"additionalProperties":false}"#,
        method: McpToolMethod::Get,
        path: "/me/epg",
        kind: McpToolKind::Read,
        audience: McpAudience::Player,
        feature: None,
        redact_secrets: false,
        destructive: false,
        is_internal: false,
    },
    McpTool {
        name: "me_list_streams",
        description: "List all currently active playback streams belonging to the authenticated playlist user, including uid, virtual_id, member_vid, title, protocol, shared, and started_at.",
        input_schema: NO_ARGUMENTS,
        method: McpToolMethod::Get,
        path: "/me/streams",
        kind: McpToolKind::Read,
        audience: McpAudience::Player,
        feature: None,
        redact_secrets: false,
        destructive: false,
        is_internal: false,
    },
    McpTool {
        name: "me_stop_stream",
        description: "Stop and disconnect an active playback stream belonging to the authenticated playlist user by its stream uid.",
        input_schema: r#"{"type":"object","properties":{"uid":{"type":"integer","description":"Unique identifier of the stream from me_list_streams."}},"required":["uid"],"additionalProperties":false}"#,
        method: McpToolMethod::Delete,
        path: "/me/streams/{uid}",
        kind: McpToolKind::Write,
        audience: McpAudience::Player,
        feature: None,
        redact_secrets: false,
        destructive: true,
        is_internal: false,
    },
    McpTool {
        name: "me_list_sources",
        description: "List available failover source members with health status and media quality for a group channel by virtual_id (vid). Requires source_switch capability.",
        input_schema: r#"{"type":"object","properties":{"vid":{"type":"integer","description":"Virtual ID of the group channel from me_search_channels."}},"required":["vid"],"additionalProperties":false}"#,
        method: McpToolMethod::Get,
        path: "/me/channels/{vid}/failover-members",
        kind: McpToolKind::Read,
        audience: McpAudience::Player,
        feature: Some(PlayerToolFeature::SourceSwitch),
        redact_secrets: false,
        destructive: false,
        is_internal: false,
    },
    McpTool {
        name: "me_switch_source",
        description: "Switch an active stream to a specific failover member source. Requires source_switch capability.",
        input_schema: r#"{"type":"object","properties":{"uid":{"type":"integer","description":"Stream unique identifier from me_list_streams."},"member_vid":{"type":"integer","description":"Target member virtual ID from me_list_sources."}},"required":["uid","member_vid"],"additionalProperties":false}"#,
        method: McpToolMethod::Post,
        path: "/me/streams/{uid}/failover-switch",
        kind: McpToolKind::Write,
        audience: McpAudience::Player,
        feature: Some(PlayerToolFeature::SourceSwitch),
        redact_secrets: false,
        destructive: false,
        is_internal: false,
    },
    McpTool {
        name: "me_split_stream",
        description: "Split an active shared stream session off into a dedicated stream connection. Requires source_switch capability.",
        input_schema: r#"{"type":"object","properties":{"uid":{"type":"integer","description":"Stream unique identifier from me_list_streams."}},"required":["uid"],"additionalProperties":false}"#,
        method: McpToolMethod::Post,
        path: "/me/streams/{uid}/split",
        kind: McpToolKind::Write,
        audience: McpAudience::Player,
        feature: Some(PlayerToolFeature::SourceSwitch),
        redact_secrets: false,
        destructive: false,
        is_internal: false,
    },
    McpTool {
        name: "me_list_joinable",
        description: "List joinable live streams on the server that can be shared without consuming an extra provider connection. Requires joinable_streams capability.",
        input_schema: NO_ARGUMENTS,
        method: McpToolMethod::Get,
        path: "/me/streams/joinable",
        kind: McpToolKind::Read,
        audience: McpAudience::Player,
        feature: Some(PlayerToolFeature::Joinable),
        redact_secrets: false,
        destructive: false,
        is_internal: false,
    },
    McpTool {
        name: "me_list_recordings",
        description: "List recordings and tasks visible to the caller, including available status, quota summary, and current task details. Requires recording read capability. Uses internal snapshot dispatch.",
        input_schema: NO_ARGUMENTS,
        method: McpToolMethod::Get,
        path: "",
        kind: McpToolKind::Read,
        audience: McpAudience::Player,
        feature: Some(PlayerToolFeature::RecordingRead),
        redact_secrets: false,
        destructive: false,
        is_internal: true,
    },
    McpTool {
        name: "me_record_program",
        description: "Schedule a live programme recording. Workflow step 3 after me_search_channels and me_get_epg. Provide the channel virtual_id (vid), start and end times in unix timestamp seconds (program_start, program_end), and program title. Optional pre_roll_secs and post_roll_secs add padding. Visibility defaults to private (or shared if permitted). Repeated calls with the same arguments are idempotent. Potential errors include recording_quota_exceeded (insufficient storage quota), recording_concurrency_exceeded (exceeds concurrent recording limits), recording_invalid_source (channel or source unavailable).",
        input_schema: r#"{"type":"object","properties":{"vid":{"type":"integer","description":"Virtual ID of the channel from me_search_channels."},"program_start":{"type":"integer","description":"Programme start time as unix timestamp seconds from me_get_epg (start_ts)."},"program_end":{"type":"integer","description":"Programme end time as unix timestamp seconds from me_get_epg (stop_ts)."},"title":{"type":"string","description":"Title of the programme from me_get_epg."},"visibility":{"type":"string","enum":["private","shared"],"description":"Recording visibility (default: private)."},"pre_roll_secs":{"type":"integer","description":"Seconds to record before scheduled start."},"post_roll_secs":{"type":"integer","description":"Seconds to record after scheduled end."}},"required":["vid","program_start","program_end","title"],"additionalProperties":false}"#,
        method: McpToolMethod::Post,
        path: "/recording/requests",
        kind: McpToolKind::Write,
        audience: McpAudience::Player,
        feature: Some(PlayerToolFeature::RecordingWrite),
        redact_secrets: false,
        destructive: false,
        is_internal: false,
    },
    McpTool {
        name: "me_cancel_recording",
        description: "Cancel a scheduled or in-progress recording request by its id. Requires recording write capability.",
        input_schema: r#"{"type":"object","properties":{"id":{"type":"string","description":"Recording request ID from me_list_recordings."}},"required":["id"],"additionalProperties":false}"#,
        method: McpToolMethod::Post,
        path: "/recording/requests/{id}/cancel",
        kind: McpToolKind::Write,
        audience: McpAudience::Player,
        feature: Some(PlayerToolFeature::RecordingWrite),
        redact_secrets: false,
        destructive: false,
        is_internal: false,
    },
    McpTool {
        name: "me_delete_recording",
        description: "Delete a completed or failed recording request and its associated files by its id. Requires recording write capability.",
        input_schema: r#"{"type":"object","properties":{"id":{"type":"string","description":"Recording request ID from me_list_recordings."}},"required":["id"],"additionalProperties":false}"#,
        method: McpToolMethod::Delete,
        path: "/recording/requests/{id}",
        kind: McpToolKind::Write,
        audience: McpAudience::Player,
        feature: Some(PlayerToolFeature::RecordingWrite),
        redact_secrets: false,
        destructive: true,
        is_internal: false,
    },
    McpTool {
        name: "me_recording_conflicts",
        description: "Preview potential recording conflicts and capacity demand before scheduling a recording. Provide the channel virtual_id (vid), start and end times in unix timestamp seconds (program_start, program_end). Requires recording write capability. Potential errors include recording_invalid_source.",
        input_schema: r#"{"type":"object","properties":{"vid":{"type":"integer","description":"Virtual ID of the channel from me_search_channels."},"program_start":{"type":"integer","description":"Programme start time as unix timestamp seconds."},"program_end":{"type":"integer","description":"Programme end time as unix timestamp seconds."},"pre_roll_secs":{"type":"integer","description":"Seconds to record before scheduled start."},"post_roll_secs":{"type":"integer","description":"Seconds to record after scheduled end."},"priority":{"type":"integer","description":"Scheduling priority (default: 0)."}},"required":["vid","program_start","program_end"],"additionalProperties":false}"#,
        method: McpToolMethod::Post,
        path: "/recording/conflicts/preview",
        kind: McpToolKind::Read,
        audience: McpAudience::Player,
        feature: Some(PlayerToolFeature::RecordingWrite),
        redact_secrets: false,
        destructive: false,
        is_internal: false,
    },
    McpTool {
        name: "me_list_rules",
        description: "List recurring recording rules visible to the caller (own rules and visible shared rules). Requires recording read capability.",
        input_schema: NO_ARGUMENTS,
        method: McpToolMethod::Get,
        path: "/recording/rules",
        kind: McpToolKind::Read,
        audience: McpAudience::Player,
        feature: Some(PlayerToolFeature::RecordingRead),
        redact_secrets: false,
        destructive: false,
        is_internal: false,
    },
    McpTool {
        name: "me_create_rule",
        description: "Create a recurring weekly timeslot recording rule. Provide the channel virtual_id (vid), ISO 8601 weekday (1=Monday .. 7=Sunday), local start time in HH:MM format (24-hour), and duration_secs. Optional timezone (default: UTC), visibility (private or shared), pre_roll_secs, and post_roll_secs. Requires recording write capability.",
        input_schema: r#"{"type":"object","properties":{"vid":{"type":"integer","description":"Virtual ID of the channel from me_search_channels."},"weekday":{"type":"integer","minimum":1,"maximum":7,"description":"ISO 8601 weekday: 1 = Monday, 7 = Sunday."},"local_start_time":{"type":"string","description":"Local start time in 24-hour format (HH:MM), e.g. 20:00."},"duration_secs":{"type":"integer","minimum":1,"description":"Duration of the recording in seconds."},"timezone":{"type":"string","description":"IANA timezone name (default: UTC), e.g. Europe/Berlin."},"visibility":{"type":"string","enum":["private","shared"],"description":"Recording rule visibility (default: private)."},"pre_roll_secs":{"type":"integer","description":"Seconds to record before scheduled start."},"post_roll_secs":{"type":"integer","description":"Seconds to record after scheduled end."}},"required":["vid","weekday","local_start_time","duration_secs"],"additionalProperties":false}"#,
        method: McpToolMethod::Post,
        path: "/recording/rules",
        kind: McpToolKind::Write,
        audience: McpAudience::Player,
        feature: Some(PlayerToolFeature::RecordingWrite),
        redact_secrets: false,
        destructive: false,
        is_internal: false,
    },
    McpTool {
        name: "me_delete_rule",
        description: "Delete a recurring recording rule by its id. Requires recording write capability. The future parameter controls upcoming recordings ('retain' or 'cancel', default: 'retain').",
        input_schema: r#"{"type":"object","properties":{"id":{"type":"string","description":"Recording rule ID from me_list_rules."},"future":{"type":"string","enum":["retain","cancel"],"description":"How to handle upcoming recordings: retain (keep scheduled) or cancel (cancel upcoming, default: retain)."}},"required":["id"],"additionalProperties":false}"#,
        method: McpToolMethod::Delete,
        path: "/recording/rules/{id}",
        kind: McpToolKind::Write,
        audience: McpAudience::Player,
        feature: Some(PlayerToolFeature::RecordingWrite),
        redact_secrets: false,
        destructive: true,
        is_internal: false,
    },
];

pub(super) fn find_tool(name: &str) -> Option<&'static McpTool> { MCP_TOOLS.iter().find(|tool| tool.name == name) }

/// The tools of one request: [`MCP_TOOLS`] plus the plugin tools. `tools/list`
/// and `tools/call` both resolve names here, so a tool that is not listed can
/// never be called.
#[derive(Default)]
pub(super) struct ToolView {
    plugin: Vec<OwnedMcpTool>,
}

/// A plugin function as a tool: always `POST /plugins/{id}/rpc/{method}`, with
/// the secrets of the result scrubbed.
pub(super) struct OwnedMcpTool {
    pub name: String,
    pub description: String,
    pub input_schema: serde_json::Value,
    pub method: McpToolMethod,
    /// Route below `{web_ui_path}/api/v1`.
    pub path: String,
    pub kind: McpToolKind,
    /// Always `true`: a plugin's answer reaches an AI model.
    pub redact_secrets: bool,
    pub plugin_id: String,
    /// The export's `destructive: true`: `destructiveHint` of a write tool.
    pub destructive: bool,
    /// The export's `output_schema`: `outputSchema` in `tools/list`, checked
    /// against the result of a successful call.
    pub output_schema: Option<serde_json::Value>,
    /// The export's `input_scoped`: the tool takes an `input` name, and the
    /// host passes the resolved input to the guest beside the arguments.
    #[cfg_attr(not(feature = "plugins"), allow(dead_code))]
    pub input_scoped: bool,
}

#[cfg(feature = "plugins")]
impl From<&tuliprox_plugins::PluginMcpTool> for OwnedMcpTool {
    fn from(tool: &tuliprox_plugins::PluginMcpTool) -> Self {
        use tuliprox_plugins::PluginMcpToolKind;
        Self {
            name: tool.name.clone(),
            description: tool.description.clone(),
            input_schema: tool.input_schema.clone(),
            method: McpToolMethod::Post,
            path: format!(
                "/plugins/{}/rpc/{}",
                super::mcp_api::encode_path_segment(&tool.plugin_id),
                super::mcp_api::encode_path_segment(&tool.method)
            ),
            kind: match tool.kind {
                PluginMcpToolKind::Read => McpToolKind::Read,
                PluginMcpToolKind::Write => McpToolKind::Write,
            },
            redact_secrets: true,
            plugin_id: tool.plugin_id.clone(),
            destructive: tool.destructive,
            output_schema: tool.output_schema.clone(),
            input_scoped: tool.input_scoped,
        }
    }
}

impl OwnedMcpTool {
    /// The violated paths of `result` against the export's `output_schema`. The
    /// plugin host validated the schema when it derived the tool, so the same
    /// validator can check a result here.
    #[cfg(feature = "plugins")]
    pub(super) fn output_violations(&self, result: &serde_json::Value) -> Vec<String> {
        self.output_schema.as_ref().map_or_else(Vec::new, |schema| tuliprox_plugins::validate_output(schema, result))
    }

    /// Without a plugin host no plugin tool exists, so no result is ever checked.
    #[cfg(not(feature = "plugins"))]
    pub(super) fn output_violations(&self, _result: &serde_json::Value) -> Vec<String> { Vec::new() }
}

/// One tool of a [`ToolView`].
#[derive(Clone, Copy)]
pub(super) enum McpToolRef<'a> {
    Builtin(&'static McpTool),
    Plugin(&'a OwnedMcpTool),
}

impl McpToolRef<'_> {
    pub(super) fn name(&self) -> &str {
        match self {
            Self::Builtin(tool) => tool.name,
            Self::Plugin(tool) => &tool.name,
        }
    }

    pub(super) fn description(&self) -> &str {
        match self {
            Self::Builtin(tool) => tool.description,
            Self::Plugin(tool) => &tool.description,
        }
    }

    pub(super) fn schema(&self) -> serde_json::Value {
        match self {
            Self::Builtin(tool) => tool.schema(),
            Self::Plugin(tool) => tool.input_schema.clone(),
        }
    }

    pub(super) const fn kind(&self) -> McpToolKind {
        match self {
            Self::Builtin(tool) => tool.kind,
            Self::Plugin(tool) => tool.kind,
        }
    }

    pub(super) const fn method(&self) -> McpToolMethod {
        match self {
            Self::Builtin(tool) => tool.method,
            Self::Plugin(tool) => tool.method,
        }
    }

    pub(super) fn path(&self) -> &str {
        match self {
            Self::Builtin(tool) => tool.path,
            Self::Plugin(tool) => &tool.path,
        }
    }

    pub(super) const fn redact_secrets(&self) -> bool {
        match self {
            Self::Builtin(tool) => tool.redact_secrets,
            Self::Plugin(tool) => tool.redact_secrets,
        }
    }

    pub(super) const fn audience(&self) -> McpAudience {
        match self {
            Self::Builtin(tool) => tool.audience,
            Self::Plugin(_) => McpAudience::Admin,
        }
    }

    pub(super) const fn feature(&self) -> Option<PlayerToolFeature> {
        match self {
            Self::Builtin(tool) => tool.feature,
            Self::Plugin(_) => None,
        }
    }

    pub(super) const fn is_internal(&self) -> bool {
        match self {
            Self::Builtin(tool) => tool.is_internal,
            Self::Plugin(_) => false,
        }
    }

    /// The export's `output_schema`, which `tools/list` shows as `outputSchema`.
    /// Built-in tools declare none.
    pub(super) fn output_schema(&self) -> Option<serde_json::Value> {
        match self {
            Self::Builtin(_) => None,
            Self::Plugin(tool) => tool.output_schema.clone(),
        }
    }

    /// The violated paths of a result against [`McpToolRef::output_schema`];
    /// empty when there is no schema or the result matches it.
    pub(super) fn output_violations(&self, result: &serde_json::Value) -> Vec<String> {
        match self {
            Self::Builtin(_) => Vec::new(),
            Self::Plugin(tool) => tool.output_violations(result),
        }
    }
}

impl ToolView {
    /// `plugin_tools_enabled` is the `mcp.plugin_tools` switch; `plugin_tools` is
    /// not even asked for while it is off. A plugin tool named like a built-in is
    /// dropped here too, whatever the plugin host did.
    pub(super) fn new(plugin_tools_enabled: bool, plugin_tools: impl FnOnce() -> Vec<OwnedMcpTool>) -> Self {
        if !plugin_tools_enabled {
            return Self::default();
        }
        let mut plugin = plugin_tools();
        plugin.retain(|tool| !MCP_TOOLS.iter().any(|builtin| builtin.name == tool.name));
        Self { plugin }
    }

    /// Built-ins first; a plugin tool can never shadow one.
    pub(super) fn find(&self, name: &str) -> Option<McpToolRef<'_>> {
        find_tool(name)
            .map(McpToolRef::Builtin)
            .or_else(|| self.plugin.iter().find(|tool| tool.name == name).map(McpToolRef::Plugin))
    }

    /// What `tools/list` shows: write tools only when `read_only` is off.
    #[cfg(test)]
    pub(super) fn visible(&self, read_only: bool) -> impl Iterator<Item = McpToolRef<'_>> {
        MCP_TOOLS.iter().map(McpToolRef::Builtin).chain(self.plugin.iter().map(McpToolRef::Plugin)).filter(
            move |tool| tool.audience() == McpAudience::Admin && (!read_only || tool.kind() == McpToolKind::Read),
        )
    }

    /// What `tools/list` shows for the caller: Admin tools for web users, Player tools for API users.
    pub(super) fn visible_for_caller<'a>(
        &'a self,
        caller: &'a CallerContext,
        admin_read_only: bool,
        player_tools: shared::model::McpPlayerTools,
        app_state: &'a crate::api::model::AppState,
    ) -> impl Iterator<Item = McpToolRef<'a>> {
        MCP_TOOLS
            .iter()
            .map(McpToolRef::Builtin)
            .chain(self.plugin.iter().map(McpToolRef::Plugin))
            .filter(move |tool| caller.allows_tool(tool, admin_read_only, player_tools, app_state))
    }

    /// Finds a tool by name that is visible to `caller`. Hidden tools return `None`.
    pub(super) fn find_for_caller(
        &self,
        name: &str,
        caller: &CallerContext,
        admin_read_only: bool,
        player_tools: shared::model::McpPlayerTools,
        app_state: &crate::api::model::AppState,
    ) -> Option<McpToolRef<'_>> {
        let tool = self.find(name)?;
        match caller {
            CallerContext::Denied => None,
            CallerContext::NoAuth | CallerContext::WebUser => {
                if tool.audience() != McpAudience::Admin {
                    return None;
                }
                Some(tool)
            }
            CallerContext::ApiUser { .. } => {
                if caller.allows_tool(&tool, admin_read_only, player_tools, app_state) {
                    Some(tool)
                } else {
                    None
                }
            }
        }
    }
}

/// Context of the caller identified by Bearer token or absence of auth.
#[derive(Debug, Clone)]
pub(super) enum CallerContext {
    NoAuth,
    WebUser,
    Denied,
    ApiUser {
        claims: shared::model::Claims,
        user: std::sync::Arc<tuliprox_core::model::ProxyUserCredentials>,
        target: std::sync::Arc<tuliprox_core::model::ConfigTarget>,
        effective_permissions: shared::model::PermissionSet,
    },
}

impl CallerContext {
    pub(super) fn is_feature_effective(
        &self,
        app_state: &crate::api::model::AppState,
        feature: PlayerToolFeature,
    ) -> bool {
        let Self::ApiUser { user, effective_permissions, .. } = self else {
            return false;
        };
        match feature {
            PlayerToolFeature::SourceSwitch => user.player_features.source_switch,
            PlayerToolFeature::Joinable => user.player_features.joinable_streams,
            PlayerToolFeature::RecordingRead => {
                crate::api::model::recording::recording_supervisor::recording_enabled(&app_state.app_config)
                    && effective_permissions.contains(shared::model::Permission::RecordingRead)
            }
            PlayerToolFeature::RecordingWrite => {
                crate::api::model::recording::recording_supervisor::recording_enabled(&app_state.app_config)
                    && effective_permissions.contains(shared::model::Permission::RecordingCreate)
            }
        }
    }

    pub(super) fn allows_tool(
        &self,
        tool: &McpToolRef<'_>,
        admin_read_only: bool,
        player_tools: shared::model::McpPlayerTools,
        app_state: &crate::api::model::AppState,
    ) -> bool {
        match self {
            Self::Denied => false,
            Self::NoAuth | Self::WebUser => {
                tool.audience() == McpAudience::Admin && (!admin_read_only || tool.kind() == McpToolKind::Read)
            }
            Self::ApiUser { .. } => {
                if tool.audience() != McpAudience::Player {
                    return false;
                }
                match player_tools {
                    shared::model::McpPlayerTools::Off => false,
                    shared::model::McpPlayerTools::Read => {
                        if tool.kind() != McpToolKind::Read {
                            return false;
                        }
                        tool.feature().is_none_or(|f| self.is_feature_effective(app_state, f))
                    }
                    shared::model::McpPlayerTools::Write => {
                        tool.feature().is_none_or(|f| self.is_feature_effective(app_state, f))
                    }
                }
            }
        }
    }
}

/// The plugin tools the plugin host offers right now (its side of the switches:
/// the plugin is enabled, the export says `mcp: true`, the admin approved it);
/// none without a plugin host.
///
/// An `input_scoped` tool additionally needs at least one configured input of
/// this plugin: its name goes into the tool's required `input` enum. Without
/// one there is nothing the tool could be called with, so it is not listed.
#[cfg(feature = "plugins")]
pub(super) fn plugin_tools(app_state: &crate::api::model::AppState) -> Vec<OwnedMcpTool> {
    static BUILTIN_NAMES: std::sync::LazyLock<Vec<&'static str>> =
        std::sync::LazyLock::new(|| MCP_TOOLS.iter().map(|tool| tool.name).collect());
    let Some(plugins) = app_state.plugins.as_ref() else {
        return Vec::new();
    };
    let tools: Vec<OwnedMcpTool> = plugins.mcp_tools(&BUILTIN_NAMES).iter().map(OwnedMcpTool::from).collect();
    if !tools.iter().any(|tool| tool.input_scoped) {
        return tools;
    }
    let sources = app_state.app_config.sources.load();
    let mut kept = Vec::with_capacity(tools.len());
    for mut tool in tools {
        if tool.input_scoped {
            let names: Vec<String> = sources
                .inputs
                .iter()
                .filter(|input| {
                    input.input_type.is_plugin() && input.plugin.as_deref() == Some(tool.plugin_id.as_str())
                })
                .map(|input| input.name.to_string())
                .collect();
            if names.is_empty() {
                log::warn!(
                    "plugin tool `{}` is not offered: the export is `input_scoped` but no `type: plugin` input of plugin `{}` is configured",
                    tool.name,
                    tool.plugin_id
                );
                continue;
            }
            if !add_input_selector(&mut tool.input_schema, &names) {
                log::warn!("plugin tool `{}` is not offered: its input schema has no `properties` object", tool.name);
                continue;
            }
        }
        kept.push(tool);
    }
    kept
}

/// Add the required `input` selector to an `input_scoped` tool's schema.
/// `false` when the schema is not an object or has a non-object `properties`.
/// When `properties` is absent from an object schema, an empty object is inserted.
fn add_input_selector(schema: &mut serde_json::Value, names: &[String]) -> bool {
    let Some(object) = schema.as_object_mut() else {
        return false;
    };
    if let Some(prop_val) = object.get("properties") {
        if !prop_val.is_object() {
            return false;
        }
    } else {
        object.insert("properties".to_string(), serde_json::json!({}));
    }
    let Some(properties) = object.get_mut("properties").and_then(serde_json::Value::as_object_mut) else {
        return false;
    };
    properties.insert(
        "input".to_string(),
        serde_json::json!({
            "type": "string",
            "enum": names,
            "description": "Name of the configured input this call uses (from list_playlist_sources).",
        }),
    );
    match object.get_mut("required") {
        Some(serde_json::Value::Array(required)) => {
            if !required.iter().any(|name| name == "input") {
                required.push(serde_json::Value::String("input".to_string()));
            }
        }
        Some(_) => return false,
        None => {
            object.insert("required".to_string(), serde_json::json!(["input"]));
        }
    }
    true
}

#[cfg(not(feature = "plugins"))]
pub(super) fn plugin_tools(_app_state: &crate::api::model::AppState) -> Vec<OwnedMcpTool> { Vec::new() }

#[cfg(test)]
mod tests {
    use super::add_input_selector;
    use serde_json::json;

    #[test]
    fn the_input_selector_becomes_a_required_enum_property() {
        let names = vec!["living-room".to_string(), "bedroom".to_string()];
        let mut schema = json!({ "type": "object", "properties": { "query": { "type": "string" } } });
        assert!(add_input_selector(&mut schema, &names));
        assert_eq!(schema["properties"]["input"]["type"], "string");
        assert_eq!(schema["properties"]["input"]["enum"], json!(names));
        assert_eq!(schema["required"], json!(["input"]));
        // An existing `required` list gains `input` once.
        let mut schema = json!({
            "type": "object", "properties": { "query": { "type": "string" } }, "required": ["query"]
        });
        assert!(add_input_selector(&mut schema, &names));
        assert!(add_input_selector(&mut schema, &names));
        assert_eq!(schema["required"], json!(["query", "input"]));
        // A schema with no `properties` object gains one.
        let mut no_props = json!({ "type": "object" });
        assert!(add_input_selector(&mut no_props, &names));
        assert_eq!(no_props["properties"]["input"]["enum"], json!(names));
        assert_eq!(no_props["required"], json!(["input"]));
        // A schema with a present non-object `properties` is rejected.
        assert!(!add_input_selector(&mut json!({ "type": "object", "properties": "not-an-object" }), &names));
        assert!(!add_input_selector(&mut json!({ "type": "object", "required": "input" }), &names));
    }
}
