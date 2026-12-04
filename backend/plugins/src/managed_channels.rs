//! Per-plugin, per-destination managed live channel snapshots. Provider caches stay untouched.
use crate::{
    convert::item_type_from_wit,
    convert_epg::{channel_from_wit, programme_from_wit_v1_1, ChannelIds},
    dispatch::{count, HookDispatcher},
    host_fns,
    registry::{sha256_hex, ManagedChannelHooksBinding, PluginState},
    runtime::{call_with_deadline, CallError},
    settings::redact,
};
use log::warn;
use serde::{Deserialize, Serialize};
use shared::{
    model::{
        EpgProgramme, HookCtx, ManagedChannelsOutput, PlaylistItem, PlaylistItemHeader, PluginAbort, PluginEpgChannel,
        PluginHook, PluginHookStats, PluginRunReport, XtreamCluster, MANAGED_CHANNEL_ID_PREFIX,
    },
    utils::{Internable, PROVIDER_SCHEME_PREFIX},
};
use std::{
    collections::{HashMap, HashSet},
    path::{Path, PathBuf},
    sync::{Arc, Mutex, PoisonError},
    time::Instant,
};
use tokio::{io::AsyncReadExt, sync::Mutex as AsyncMutex};
use tuliprox_core::utils::{with_folded_epg_id, write_file_atomic};
use tuliprox_plugin_api::bindings::{
    exports::tuliprox::plugin::{
        managed_channel_hooks::{self as wit_v1, ManagedChannel},
        managed_channel_hooks_v1_1::{self as wit_v1_1, ReconcileResult},
    },
    tuliprox::plugin::{
        epg_types::EpgChannel as WitEpgChannel,
        epg_types_v1_1::EpgProgrammeV11 as WitProgrammeV11,
        types::{Channel, Cluster, ItemType},
    },
};

const MAX_CHANNELS: usize = 10_000;
const MANAGED_URL_ERROR: &str = "managed channel URL must be HTTP(S) or provider://";
const MAX_PROGRAMMES: usize = 200_000;
const MAX_GUIDE_CHANNELS: usize = 10_000;
const MAX_SNAPSHOT_BYTES_V1: usize = 16 * 1024 * 1024;
const MAX_SNAPSHOT_BYTES_V2: usize = 64 * 1024 * 1024;
const SNAPSHOT_VERSION_V1: u32 = 1;
const SNAPSHOT_VERSION_V2: u32 = 2;

#[derive(Serialize, Deserialize)]
struct SnapshotProgramme {
    #[serde(with = "shared::utils::arc_str_serde")]
    channel: Arc<str>,
    #[serde(flatten)]
    programme: EpgProgramme,
}

impl From<SnapshotProgramme> for EpgProgramme {
    fn from(entry: SnapshotProgramme) -> Self {
        let p = entry.programme;
        let mut rebuilt = EpgProgramme::new_all(p.start, p.stop, entry.channel, p.title, p.desc, p.catchup_id);
        rebuilt.categories = p.categories;
        rebuilt.is_live = p.is_live;
        rebuilt.is_new = p.is_new;
        rebuilt.previously_shown = p.previously_shown;
        rebuilt.icon = p.icon;
        rebuilt.sub_title = p.sub_title;
        rebuilt.episode_nums = p.episode_nums;
        rebuilt
    }
}

#[derive(Serialize)]
struct SnapshotV1<'a> {
    version: u32,
    owner: &'a str,
    input: &'a str,
    items: &'a [PlaylistItem],
}

/// One programme as the v2 snapshot writes it: the channel id is transient and not serialized by
/// [`EpgProgramme`] itself, so the wrapper borrows the programme and adds it.
#[derive(Serialize)]
struct SnapshotProgrammeRef<'a> {
    channel: &'a str,
    #[serde(flatten)]
    programme: &'a EpgProgramme,
}

#[derive(Serialize)]
struct SnapshotV2<'a> {
    version: u32,
    owner: &'a str,
    input: &'a str,
    items: &'a [PlaylistItem],
    programmes: Vec<SnapshotProgrammeRef<'a>>,
    guide_channels: &'a [PluginEpgChannel],
}

#[derive(Serialize, Deserialize)]
struct Snapshot {
    version: u32,
    owner: String,
    input: String,
    items: Vec<PlaylistItem>,
    #[serde(default)]
    programmes: Vec<SnapshotProgramme>,
    #[serde(default)]
    guide_channels: Vec<PluginEpgChannel>,
}

type SnapshotLocks = HashMap<PathBuf, Arc<AsyncMutex<()>>>;

pub(crate) struct ManagedSnapshots {
    root: PathBuf,
    locks: Mutex<SnapshotLocks>,
}

impl ManagedSnapshots {
    pub(crate) fn new(root: PathBuf) -> Self { Self { root, locks: Mutex::new(HashMap::new()) } }

    fn lock_for(&self, path: &Path) -> Arc<AsyncMutex<()>> {
        Arc::clone(self.locks.lock().unwrap_or_else(PoisonError::into_inner).entry(path.to_path_buf()).or_default())
    }
}

struct ManagedChannelInput {
    id: String,
    source_input: String,
    value: Channel,
    failover_group: Option<String>,
}

impl From<ManagedChannel> for ManagedChannelInput {
    fn from(managed: ManagedChannel) -> Self {
        Self { id: managed.id, source_input: managed.source_input, value: managed.value, failover_group: None }
    }
}

impl From<wit_v1_1::ManagedChannelV11> for ManagedChannelInput {
    fn from(managed: wit_v1_1::ManagedChannelV11) -> Self {
        Self {
            id: managed.id,
            source_input: managed.source_input,
            value: managed.value,
            failover_group: managed.failover_group,
        }
    }
}

fn is_valid_short_id(id: &str) -> bool {
    !id.is_empty() && id.trim() == id && id.len() <= 256 && !id.chars().any(char::is_control)
}

fn validate_short_id(id: &str, err: &str) -> Result<(), String> {
    if is_valid_short_id(id) {
        Ok(())
    } else {
        Err(err.into())
    }
}

fn normalize_failover_group(raw: Option<String>) -> Result<Option<Arc<str>>, String> {
    let Some(raw) = raw else {
        return Ok(None);
    };
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    if trimmed.len() > 256 || trimmed.chars().any(char::is_control) {
        return Err("managed failover-group must be at most 256 bytes with no control characters".into());
    }
    Ok(Some(trimmed.intern()))
}

/// The id a managed channel carries in the playlist: `plugin:` plus the sha256 of the JSON
/// `(owner, (destination, name), managed id)`. [`normalize_channels`] mints it and the
/// player rpc resolver recomputes it, so creation and lookup use one formula.
///
/// `None` when the identity cannot be serialized, which no string input can cause.
#[must_use]
pub fn managed_item_id(owner: &str, destination: &str, name: &str, managed_id: &str) -> Option<String> {
    let scope = serde_json::to_string(&(destination, name)).ok()?;
    let identity = serde_json::to_vec(&(owner, scope, managed_id)).ok()?;
    Some(format!("{MANAGED_CHANNEL_ID_PREFIX}{}", sha256_hex(&identity)))
}

fn normalize_channels(
    owner: &str,
    destination: &str,
    name: &str,
    inputs: &[String],
    channels: Vec<ManagedChannelInput>,
) -> Result<Vec<PlaylistItem>, String> {
    if channels.len() > MAX_CHANNELS {
        return Err("managed channel limit is 10000 per plugin/input".into());
    }
    let mut ids = HashSet::new();
    let mut items = Vec::with_capacity(channels.len());
    for managed in channels {
        if !inputs.contains(&managed.source_input) {
            return Err("managed source input is outside destination".into());
        }
        let input = managed.source_input.as_str();
        validate_short_id(&managed.id, "managed IDs must be unique, nonblank and at most 256 bytes")?;
        if !ids.insert(managed.id.clone()) {
            return Err("managed IDs must be unique, nonblank and at most 256 bytes".into());
        }
        let failover_group = normalize_failover_group(managed.failover_group)?;
        let channel = managed.value;
        if channel.cluster != Cluster::Live
            || !matches!(
                channel.item_type,
                ItemType::Live | ItemType::LiveUnknown | ItemType::LiveHls | ItemType::LiveDash
            )
        {
            return Err("managed channels currently support live streams only".into());
        }
        // `provider://<name>/...` is the URL form of an input bound to a provider
        // profile; the stream path resolves it like any other item of that input.
        // The resolver matches the lowercase prefix only, while `Url::parse`
        // lowercases the scheme, so the raw text is checked for that prefix.
        let url = reqwest::Url::parse(&channel.url).map_err(|_| MANAGED_URL_ERROR.to_string())?;
        let scheme_ok = match url.scheme() {
            "http" | "https" => true,
            "provider" => channel.url.starts_with(PROVIDER_SCHEME_PREFIX),
            _ => false,
        };
        if !scheme_ok || url.host_str().is_none_or(str::is_empty) {
            return Err(format!("{MANAGED_URL_ERROR}, got scheme `{}`", url.scheme()));
        }
        let id =
            managed_item_id(owner, destination, name, &managed.id).ok_or("managed identity serialization failed")?;
        let name = if channel.name.trim().is_empty() { channel.title.clone() } else { channel.name };
        if name.trim().is_empty() {
            return Err("managed channel name is required".into());
        }
        let title = if channel.title.is_empty() { name.clone() } else { channel.title };
        let mut header = PlaylistItemHeader {
            id: id.as_str().intern(),
            input_stream_id: id.intern(),
            input_name: input.intern(),
            name: name.intern(),
            title: title.intern(),
            group: if channel.group.trim().is_empty() { "Uncategorized".intern() } else { channel.group.intern() },
            url: channel.url.intern(),
            logo: channel.logo.intern(),
            epg_channel_id: channel.epg_id.filter(|id| !id.trim().is_empty()).map(Internable::intern),
            chno: channel.chno.unwrap_or(0),
            item_type: item_type_from_wit(channel.item_type),
            xtream_cluster: XtreamCluster::Live,
            failover_group,
            ..PlaylistItemHeader::default()
        };
        header.gen_uuid();
        items.push(PlaylistItem { header });
    }
    Ok(items)
}

fn normalize_guide_channels(guide_channels: Vec<WitEpgChannel>) -> Result<Vec<PluginEpgChannel>, String> {
    if guide_channels.len() > MAX_GUIDE_CHANNELS {
        return Err("managed guide channel limit is 10000 per binding".into());
    }
    let mut seen = HashSet::with_capacity(guide_channels.len());
    let mut out = Vec::with_capacity(guide_channels.len());
    for guide in guide_channels {
        validate_short_id(
            &guide.id,
            "managed guide channel IDs must be nonblank and at most 256 bytes with no control characters",
        )?;
        let inserted = with_folded_epg_id(&guide.id, |folded| seen.insert(folded.to_string()));
        if !inserted {
            return Err("managed guide channel IDs must be unique (case-insensitively)".into());
        }
        out.push(channel_from_wit(guide));
    }
    Ok(out)
}

fn normalize_programmes(
    programmes: Vec<WitProgrammeV11>,
    items: &[PlaylistItem],
    guide_channels: &[PluginEpgChannel],
) -> Result<Vec<EpgProgramme>, String> {
    if programmes.len() > MAX_PROGRAMMES {
        return Err("managed programme limit is 200000 per binding".into());
    }
    let mut ids = ChannelIds::default();
    for item in items {
        if let Some(epg_id) = &item.header.epg_channel_id {
            ids.add(epg_id);
        }
    }
    for guide in guide_channels {
        let id: Arc<str> = guide.id.as_str().intern();
        ids.add(&id);
    }
    let mut out = Vec::with_capacity(programmes.len());
    for programme in programmes {
        if programme.stop <= programme.start {
            return Err("managed programme stop must be greater than start".into());
        }
        if programme.channel.trim().is_empty() {
            return Err("managed programme channel must be non-empty".into());
        }
        let converted = programme_from_wit_v1_1(programme, &ids).ok_or_else(|| {
            "managed programme channel does not match any returned channel epg_id or guide channel".to_string()
        })?;
        out.push(converted);
    }
    Ok(out)
}

fn normalize_v1(
    owner: &str,
    destination: &str,
    name: &str,
    inputs: &[String],
    channels: Vec<ManagedChannel>,
) -> Result<ManagedChannelsOutput, String> {
    let mut items =
        normalize_channels(owner, destination, name, inputs, channels.into_iter().map(Into::into).collect())?;
    // v1 predates epg-id validation and its snapshots must stay compatible. An invalid id would break
    // the guide, but rejecting the whole snapshot would drop every channel, so only the id is dropped.
    for item in &mut items {
        let Some(epg_id) = item.header.epg_channel_id.as_ref() else {
            continue;
        };
        if is_valid_short_id(epg_id) {
            continue;
        }
        warn!("Dropping invalid epg id from managed channel '{}' (plugin snapshot v1)", item.header.name);
        item.header.epg_channel_id = None;
    }
    Ok(ManagedChannelsOutput { items, programmes: Vec::new(), guide_channels: Vec::new() })
}

fn normalize_v1_1(
    owner: &str,
    destination: &str,
    name: &str,
    inputs: &[String],
    result: ReconcileResult,
) -> Result<ManagedChannelsOutput, String> {
    let items =
        normalize_channels(owner, destination, name, inputs, result.channels.into_iter().map(Into::into).collect())?;
    // A v1-1 channel's EPG id selects the programmes the plugin owns. A malformed id would survive into the
    // guide and every XMLTV reference, so it rejects the whole result like the other v1-1 fields.
    for item in &items {
        if let Some(epg_id) = &item.header.epg_channel_id {
            validate_short_id(
                epg_id,
                "managed epg-id must be at most 256 bytes with no surrounding whitespace or control characters",
            )?;
        }
    }
    let guide_channels = normalize_guide_channels(result.guide_channels)?;
    let programmes = normalize_programmes(result.programmes, &items, &guide_channels)?;
    Ok(ManagedChannelsOutput { items, programmes, guide_channels })
}

fn retain_valid_programmes(output: &mut ManagedChannelsOutput) {
    let mut allowed = HashSet::new();
    for item in &output.items {
        if let Some(epg_id) = &item.header.epg_channel_id {
            with_folded_epg_id(epg_id, |folded| {
                allowed.insert(folded.to_string());
            });
        }
    }
    for guide in &output.guide_channels {
        with_folded_epg_id(&guide.id, |folded| {
            allowed.insert(folded.to_string());
        });
    }
    output.programmes.retain(|programme| {
        with_folded_epg_id(programme.get_transient_channel_id(), |folded| allowed.contains(folded))
    });
}

async fn read_scoped_snapshot(path: &Path, owner: &str, input: &str) -> Result<Option<ManagedChannelsOutput>, String> {
    let file = match tokio::fs::File::open(path).await {
        Ok(file) => file,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(_) => return Err("cannot read managed channel snapshot".into()),
    };
    let mut bytes = Vec::new();
    file.take((MAX_SNAPSHOT_BYTES_V2 + 1) as u64)
        .read_to_end(&mut bytes)
        .await
        .map_err(|_| "cannot read managed channel snapshot")?;
    if bytes.len() > MAX_SNAPSHOT_BYTES_V2 {
        return Err("managed snapshot exceeds 64 MiB".into());
    }
    let mut snapshot: Snapshot = serde_json::from_slice(&bytes).map_err(|_| "invalid managed channel snapshot")?;
    match snapshot.version {
        SNAPSHOT_VERSION_V1 => {
            if bytes.len() > MAX_SNAPSHOT_BYTES_V1 {
                return Err("managed snapshot exceeds 16 MiB".into());
            }
            if !snapshot.programmes.is_empty() || !snapshot.guide_channels.is_empty() {
                return Err("managed snapshot identity mismatch".into());
            }
        }
        SNAPSHOT_VERSION_V2 => {
            if snapshot.programmes.len() > MAX_PROGRAMMES || snapshot.guide_channels.len() > MAX_GUIDE_CHANNELS {
                return Err("managed snapshot exceeds limits".into());
            }
        }
        _ => return Err("managed snapshot identity mismatch".into()),
    }
    if snapshot.owner != owner
        || snapshot.input != input
        || snapshot.items.len() > MAX_CHANNELS
        || snapshot.items.iter().any(|item| !item.header.id.starts_with(MANAGED_CHANNEL_ID_PREFIX))
    {
        return Err("managed snapshot identity mismatch".into());
    }
    for item in &mut snapshot.items {
        item.header.gen_uuid();
    }
    let programmes = snapshot.programmes.into_iter().map(Into::into).collect();
    Ok(Some(ManagedChannelsOutput { items: snapshot.items, programmes, guide_channels: snapshot.guide_channels }))
}

fn serialize_v1_snapshot(owner: &str, key: &str, items: &[PlaylistItem]) -> Result<Vec<u8>, CallError> {
    let snapshot = SnapshotV1 { version: SNAPSHOT_VERSION_V1, owner, input: key, items };
    let bytes =
        serde_json::to_vec(&snapshot).map_err(|_| CallError::Trap("cannot serialize managed snapshot".into()))?;
    if bytes.len() > MAX_SNAPSHOT_BYTES_V1 {
        return Err(CallError::Trap("managed snapshot exceeds 16 MiB".into()));
    }
    Ok(bytes)
}

fn serialize_v2_snapshot(owner: &str, key: &str, output: &ManagedChannelsOutput) -> Result<Vec<u8>, CallError> {
    // Borrowed throughout: a snapshot can carry 200,000 programmes, so it is never cloned to be written.
    let snapshot = SnapshotV2 {
        version: SNAPSHOT_VERSION_V2,
        owner,
        input: key,
        items: &output.items,
        programmes: output
            .programmes
            .iter()
            .map(|programme| SnapshotProgrammeRef { channel: programme.get_transient_channel_id().as_ref(), programme })
            .collect(),
        guide_channels: &output.guide_channels,
    };
    let bytes =
        serde_json::to_vec(&snapshot).map_err(|_| CallError::Trap("cannot serialize managed snapshot".into()))?;
    if bytes.len() > MAX_SNAPSHOT_BYTES_V2 {
        return Err(CallError::Trap("managed snapshot exceeds 64 MiB".into()));
    }
    Ok(bytes)
}

#[allow(clippy::too_many_arguments, reason = "internal reconcile call context")]
async fn execute_reconcile(
    dispatcher: &HookDispatcher<'_>,
    loaded: &crate::registry::LoadedPlugin,
    plugin: &str,
    key: &str,
    destination: &str,
    name: &str,
    req: &wit_v1::Request,
    inputs: &[String],
    path: &Path,
) -> Result<ManagedChannelsOutput, CallError> {
    let binding = loaded
        .managed_channels
        .as_ref()
        .ok_or_else(|| CallError::Instantiate("managed insertion export missing".into()))?;
    let mut live = dispatcher.open(loaded).await?;
    let instance = live.instance();
    let (output, bytes) = match binding {
        ManagedChannelHooksBinding::V1(indices) => {
            let guest = indices.load(live.store_mut(), &instance).map_err(|e| CallError::Trap(format!("{e:#}")))?;
            let channels = call_with_deadline(live.limits(), guest.call_reconcile(live.armed(), req)).await;
            host_fns::end_call(live.store_mut().data_mut()).await;
            let channels = channels?.map_err(CallError::Trap)?;
            if channels.len() > MAX_CHANNELS {
                return Err(CallError::Trap("managed channel limit is 10000 per binding".into()));
            }
            let output = normalize_v1(plugin, destination, name, inputs, channels).map_err(CallError::Trap)?;
            let bytes = serialize_v1_snapshot(plugin, key, &output.items)?;
            (output, bytes)
        }
        ManagedChannelHooksBinding::V1_1(indices) => {
            let guest = indices.load(live.store_mut(), &instance).map_err(|e| CallError::Trap(format!("{e:#}")))?;
            let result = call_with_deadline(live.limits(), guest.call_reconcile(live.armed(), req)).await;
            host_fns::end_call(live.store_mut().data_mut()).await;
            let result = result?.map_err(CallError::Trap)?;
            let output = normalize_v1_1(plugin, destination, name, inputs, result).map_err(CallError::Trap)?;
            let bytes = serialize_v2_snapshot(plugin, key, &output)?;
            (output, bytes)
        }
    };
    write_file_atomic(path, &bytes).await.map_err(|_| CallError::Trap("cannot save managed snapshot".into()))?;
    Ok(output)
}

impl ManagedSnapshots {
    pub(crate) async fn reconcile(
        &self,
        dispatcher: &HookDispatcher<'_>,
        plugin: &str,
        request: &shared::model::ManagedChannelRequest<'_>,
        report: &mut PluginRunReport,
    ) -> Result<ManagedChannelsOutput, PluginAbort> {
        use shared::model::{ManagedChannelStage, ManagedDestination};
        const HOOK: PluginHook = PluginHook::ManagedChannels;
        let abort = |reason: String| PluginAbort { plugin: plugin.intern(), hook: HOOK, reason };
        let (kind, point, scope) = match (request.destination, request.stage) {
            (ManagedDestination::Input, None) => {
                (wit_v1::DestinationKind::Input, wit_v1::InsertionPoint::Input, "input")
            }
            (ManagedDestination::Target, Some(ManagedChannelStage::BeforeFilter)) => {
                (wit_v1::DestinationKind::Target, wit_v1::InsertionPoint::BeforeFilter, "before_filter")
            }
            (ManagedDestination::Target, Some(ManagedChannelStage::AfterFilter)) => {
                (wit_v1::DestinationKind::Target, wit_v1::InsertionPoint::AfterFilter, "after_filter")
            }
            _ => return Err(abort("invalid managed insertion destination/stage".into())),
        };
        let Some(record) = dispatcher.record(plugin) else { return Ok(ManagedChannelsOutput::default()) };
        let Some(loaded) = record
            .loaded
            .as_ref()
            .filter(|loaded| loaded.hooks.contains(&HOOK) && loaded.env.capabilities.playlist_write)
        else {
            return Ok(ManagedChannelsOutput::default());
        };
        if !matches!(record.state(), PluginState::Enabled | PluginState::Failed) {
            return Ok(ManagedChannelsOutput::default());
        }
        let dest_str = match request.destination {
            ManagedDestination::Input => "input",
            ManagedDestination::Target => "target",
        };
        let key = serde_json::to_string(&(dest_str, scope, request.name))
            .map_err(|_| abort("invalid managed binding scope".into()))?;
        let path = self.root.join(plugin).join("bindings").join(format!("{}.json", sha256_hex(key.as_bytes())));
        let lock = self.lock_for(&path);
        let _guard = lock.lock().await;
        let mut previous = read_scoped_snapshot(&path, plugin, &key).await.map_err(abort)?.unwrap_or_default();
        // Revoking an input from a target also revokes cached channels using its credentials.
        let before_items = previous.items.len();
        previous.items.retain(|item| request.inputs.iter().any(|name| name.as_str() == &*item.header.input_name));
        if previous.items.len() != before_items {
            retain_valid_programmes(&mut previous);
        }
        if record.state() == PluginState::Failed {
            report.ran(loaded.current_fingerprint().stats());
            return Ok(previous);
        }
        let started = Instant::now();
        let ctx = match request.destination {
            ManagedDestination::Input => HookCtx::new("").with_input(request.name),
            ManagedDestination::Target => HookCtx::new(request.name),
        };
        let req = wit_v1::Request { kind, name: request.name.into(), point, inputs: request.inputs.to_vec() };
        let outcome =
            execute_reconcile(dispatcher, loaded, plugin, &key, dest_str, request.name, &req, request.inputs, &path)
                .await
                .map_err(|err| match err {
                    CallError::Trap(text) => CallError::Trap(redact(&text, &loaded.env.secrets)),
                    CallError::Instantiate(text) => CallError::Instantiate(redact(&text, &loaded.env.secrets)),
                    other => other,
                });
        let mut stats = PluginHookStats::new(plugin, HOOK);
        stats.kept = count(outcome.as_ref().map_or(0, |out| out.items.len()));
        let _ =
            HookDispatcher::settle(record, loaded, HOOK, &ctx, stats, started, outcome.as_ref().map(|_| ()), report);
        Ok(outcome.unwrap_or(previous))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use shared::model::PlaylistEntry;
    use tuliprox_plugin_api::bindings::tuliprox::plugin::{
        epg_types::EpgCategory as WitCategory, epg_types_v1_1::EpgEpisodeNum as WitEpisodeNum, types::Channel,
    };

    fn channel(id: &str, source: &str, url: &str) -> ManagedChannel {
        ManagedChannel {
            id: id.into(),
            source_input: source.into(),
            value: Channel {
                handle: 1,
                name: "Team".into(),
                title: String::new(),
                group: "Sports".into(),
                url: url.into(),
                epg_id: None,
                logo: String::new(),
                chno: None,
                item_type: ItemType::Live,
                cluster: Cluster::Live,
                input_name: "untrusted".into(),
                input_stream_id: "untrusted".into(),
                extra: vec![],
            },
        }
    }

    fn channel_v1_1(
        id: &str,
        source: &str,
        url: &str,
        epg_id: Option<&str>,
        failover_group: Option<&str>,
    ) -> wit_v1_1::ManagedChannelV11 {
        let mut base = channel(id, source, url);
        base.value.epg_id = epg_id.map(ToString::to_string);
        wit_v1_1::ManagedChannelV11 {
            id: base.id,
            source_input: base.source_input,
            value: base.value,
            failover_group: failover_group.map(ToString::to_string),
        }
    }

    fn programme(channel: &str, start: i64, stop: i64) -> WitProgrammeV11 {
        WitProgrammeV11 {
            channel: channel.into(),
            start,
            stop,
            title: Some("Match".into()),
            description: Some("Desc".into()),
            categories: vec![WitCategory { value: "Sports".into(), lang: Some("en".into()) }],
            catchup_id: None,
            icon: None,
            is_live: true,
            is_new: false,
            previously_shown: false,
            extra: vec![],
            sub_title: Some("Sub".into()),
            episode_nums: vec![WitEpisodeNum { system: Some("xmltv_ns".into()), value: "1.0".into() }],
        }
    }

    fn guide_channel(id: &str) -> WitEpgChannel {
        WitEpgChannel { id: id.into(), names: vec!["Guide".into()], icon: Some("https://img/g.png".into()) }
    }

    #[test]
    fn identity_is_scoped_and_source_cannot_be_spoofed() {
        let allowed = vec!["provider".to_string()];
        let first =
            normalize_v1("owner", "target", "target-a", &allowed, vec![channel("team", "provider", "https://host/1")])
                .unwrap()
                .items;
        let changed =
            normalize_v1("owner", "target", "target-a", &allowed, vec![channel("team", "provider", "https://host/2")])
                .unwrap()
                .items;
        assert_eq!(first[0].get_uuid(), changed[0].get_uuid());
        let elsewhere =
            normalize_v1("owner", "target", "target-b", &allowed, vec![channel("team", "provider", "https://host/1")])
                .unwrap()
                .items;
        assert_ne!(first[0].get_uuid(), elsewhere[0].get_uuid());
        assert_eq!(&*first[0].header.input_name, "provider");
        assert!(normalize_v1(
            "owner",
            "target",
            "target-a",
            &allowed,
            vec![channel("team", "outside", "https://host/1")]
        )
        .is_err());
    }

    #[test]
    fn the_managed_item_id_matches_the_published_formula() {
        // Pinned with the pre-refactor `normalize_channels` expression: the id a managed
        // channel is created with and the id the player rpc resolver recomputes agree.
        let allowed = vec!["provider".to_string()];
        assert_eq!(
            managed_item_id("matchday", "target", "Main TV", "matchday-event-401547417").as_deref(),
            Some("plugin:66d4cb09bf0d973ff47ef4e536081527aa9666ce1c435fb25b5b29b1aead7cbe")
        );
        assert_eq!(
            managed_item_id("matchday", "input", "Provider A", "matchday-team-DET").as_deref(),
            Some("plugin:16caa980e6c91ee06b4a949e28cd5ecce96daef3127260747f098a71f574923d")
        );

        let items = normalize_v1(
            "matchday",
            "target",
            "Main TV",
            &allowed,
            vec![channel("matchday-event-401547417", "provider", "https://host/1")],
        )
        .unwrap()
        .items;
        assert_eq!(
            items[0].header.id.as_ref(),
            "plugin:66d4cb09bf0d973ff47ef4e536081527aa9666ce1c435fb25b5b29b1aead7cbe"
        );
    }

    #[test]
    fn provider_scheme_urls_are_accepted() {
        // A source input bound to a `provider://` profile hands out such URLs; a
        // managed channel copies them and the stream resolves them like any item
        // of that input.
        let allowed = vec!["provider".to_string()];
        let url = "provider://mirror/live/user/pass/1.ts";
        let items =
            normalize_v1("owner", "target", "target", &allowed, vec![channel("team", "provider", url)]).unwrap().items;
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].header.url.as_ref(), url);
    }

    #[test]
    fn invalid_snapshots_are_rejected_in_full() {
        let allowed = vec!["provider".to_string()];
        for id in ["", " ", " team", "team\n"] {
            assert!(normalize_v1(
                "owner",
                "target",
                "target",
                &allowed,
                vec![channel(id, "provider", "https://host/1")]
            )
            .is_err());
        }
        for url in ["file:///etc/passwd", "relative", "provider://", "provider:/example/1", "PROVIDER://example/1"] {
            assert!(
                normalize_v1("owner", "target", "target", &allowed, vec![channel("team", "provider", url)]).is_err()
            );
        }
        assert!(normalize_v1(
            "owner",
            "target",
            "target",
            &allowed,
            vec![channel("team", "provider", "https://host/1"), channel("team", "provider", "https://host/2")]
        )
        .is_err());
    }

    #[test]
    fn v1_drops_an_invalid_epg_id_instead_of_rejecting_the_snapshot() {
        let allowed = vec!["provider".to_string()];
        let too_long = "e".repeat(257);
        let mut valid = channel("valid", "provider", "https://host/1");
        valid.value.epg_id = Some("Team.One".into());
        let mut control = channel("control", "provider", "https://host/2");
        control.value.epg_id = Some("Team\u{1}One".into());
        let mut spaced = channel("spaced", "provider", "https://host/3");
        spaced.value.epg_id = Some(" Team.One ".into());
        let mut long = channel("long", "provider", "https://host/4");
        long.value.epg_id = Some(too_long);

        let out = normalize_v1("owner", "target", "target", &allowed, vec![valid, control, spaced, long]).unwrap();

        assert_eq!(out.items.len(), 4, "an invalid epg id must not reject the v1 snapshot");
        assert_eq!(out.items[0].header.epg_channel_id.as_deref(), Some("Team.One"));
        for item in &out.items[1..] {
            assert_eq!(item.header.epg_channel_id, None, "invalid epg ids are dropped");
        }
    }

    #[test]
    fn v1_1_epg_ids_are_validated_like_short_ids() {
        let allowed = vec!["provider".to_string()];
        let too_long = "e".repeat(257);
        for bad in ["x\u{1}y", "bad\nid", " Team.One", "Team.One ", too_long.as_str()] {
            assert!(
                normalize_v1_1(
                    "owner",
                    "target",
                    "target",
                    &allowed,
                    ReconcileResult {
                        channels: vec![channel_v1_1("c1", "provider", "https://host/1", Some(bad), None)],
                        programmes: vec![],
                        guide_channels: vec![],
                    },
                )
                .is_err(),
                "epg-id {bad:?} must reject the whole result"
            );
        }
        // A blank epg-id is no id, and 256 bytes is still accepted.
        let longest = "e".repeat(256);
        let out = normalize_v1_1(
            "owner",
            "target",
            "target",
            &allowed,
            ReconcileResult {
                channels: vec![channel_v1_1("c1", "provider", "https://host/1", Some(longest.as_str()), None)],
                programmes: vec![],
                guide_channels: vec![],
            },
        )
        .unwrap();
        assert_eq!(out.items[0].header.epg_channel_id.as_deref(), Some(longest.as_str()));
    }

    #[test]
    fn failover_group_is_trimmed_and_validated() {
        let allowed = vec!["provider".to_string()];
        let out = normalize_v1_1(
            "owner",
            "target",
            "target",
            &allowed,
            ReconcileResult {
                channels: vec![
                    channel_v1_1("c1", "provider", "https://host/1", None, Some("  group-a  ")),
                    channel_v1_1("c2", "provider", "https://host/2", None, Some("   ")),
                    channel_v1_1("c3", "provider", "https://host/3", None, None),
                ],
                programmes: vec![],
                guide_channels: vec![],
            },
        )
        .unwrap();
        assert_eq!(out.items[0].header.failover_group.as_deref(), Some("group-a"));
        assert_eq!(out.items[1].header.failover_group, None);
        assert_eq!(out.items[2].header.failover_group, None);

        let too_long = "a".repeat(257);
        for bad in [too_long.as_str(), "bad\ngroup", "bad\x00group"] {
            assert!(normalize_v1_1(
                "owner",
                "target",
                "target",
                &allowed,
                ReconcileResult {
                    channels: vec![channel_v1_1("c1", "provider", "https://host/1", None, Some(bad))],
                    programmes: vec![],
                    guide_channels: vec![],
                },
            )
            .is_err());
        }
    }

    #[test]
    fn programmes_and_guide_channels_validate_ids_times_and_limits() {
        let allowed = vec!["provider".to_string()];
        let out = normalize_v1_1(
            "owner",
            "target",
            "target",
            &allowed,
            ReconcileResult {
                channels: vec![channel_v1_1("c1", "provider", "https://host/1", Some("Team.One"), Some("fg"))],
                programmes: vec![programme("team.one", 100, 200), programme("GUIDE.ONE", 300, 400)],
                guide_channels: vec![guide_channel("Guide.One")],
            },
        )
        .unwrap();
        assert_eq!(out.programmes.len(), 2);
        assert_eq!(out.programmes[0].get_transient_channel_id().as_ref(), "Team.One");
        assert_eq!(out.programmes[0].sub_title.as_deref(), Some("Sub"));
        assert_eq!(out.programmes[1].get_transient_channel_id().as_ref(), "Guide.One");
        assert_eq!(out.guide_channels.len(), 1);
        assert_eq!(out.guide_channels[0].id, "Guide.One");

        // Invalid programme: stop <= start
        for (start, stop) in [(100, 100), (200, 100)] {
            assert!(normalize_v1_1(
                "owner",
                "target",
                "target",
                &allowed,
                ReconcileResult {
                    channels: vec![channel_v1_1("c1", "provider", "https://host/1", Some("Team.One"), None)],
                    programmes: vec![programme("Team.One", start, stop)],
                    guide_channels: vec![],
                },
            )
            .is_err());
        }

        // Empty programme channel rejected even when only one channel exists
        assert!(normalize_v1_1(
            "owner",
            "target",
            "target",
            &allowed,
            ReconcileResult {
                channels: vec![channel_v1_1("c1", "provider", "https://host/1", Some("Team.One"), None)],
                programmes: vec![programme("", 100, 200)],
                guide_channels: vec![],
            },
        )
        .is_err());

        // Unknown programme channel rejected
        assert!(normalize_v1_1(
            "owner",
            "target",
            "target",
            &allowed,
            ReconcileResult {
                channels: vec![channel_v1_1("c1", "provider", "https://host/1", Some("Team.One"), None)],
                programmes: vec![programme("other.channel", 100, 200)],
                guide_channels: vec![],
            },
        )
        .is_err());

        // Duplicate guide channel id (case-insensitive) rejected
        assert!(normalize_v1_1(
            "owner",
            "target",
            "target",
            &allowed,
            ReconcileResult {
                channels: vec![],
                programmes: vec![],
                guide_channels: vec![guide_channel("Guide.One"), guide_channel("guide.one")],
            },
        )
        .is_err());

        // Invalid guide channel ids rejected
        let too_long = "g".repeat(257);
        for bad in ["", " ", " guide", "g\n", too_long.as_str()] {
            assert!(normalize_v1_1(
                "owner",
                "target",
                "target",
                &allowed,
                ReconcileResult { channels: vec![], programmes: vec![], guide_channels: vec![guide_channel(bad)] },
            )
            .is_err());
        }

        // Limits: guide channels > 10_000 and programmes > 200_000
        let too_many_guides: Vec<_> = (0..=MAX_GUIDE_CHANNELS).map(|i| guide_channel(&format!("g-{i}"))).collect();
        assert!(normalize_guide_channels(too_many_guides).is_err());

        let too_many_progs: Vec<_> = (0..=MAX_PROGRAMMES).map(|_| programme("Guide.One", 100, 200)).collect();
        assert!(normalize_programmes(
            too_many_progs,
            &[],
            &[PluginEpgChannel { id: "Guide.One".into(), names: vec![], icon: None }]
        )
        .is_err());
    }

    #[tokio::test]
    async fn missing_snapshot_differs_from_corrupt_or_wrong_owner_data() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("snapshot.json");
        assert!(read_scoped_snapshot(&path, "owner", "scope").await.unwrap().is_none());
        tokio::fs::write(&path, b"{truncated").await.unwrap();
        assert!(read_scoped_snapshot(&path, "owner", "scope").await.is_err());
        let snapshot = SnapshotV1 { version: 1, owner: "other", input: "scope", items: &[] };
        tokio::fs::write(&path, serde_json::to_vec(&snapshot).unwrap()).await.unwrap();
        assert!(read_scoped_snapshot(&path, "owner", "scope").await.is_err());
    }

    #[tokio::test]
    async fn v1_and_v2_snapshots_roundtrip_and_enforce_version_size_caps() {
        let dir = tempfile::tempdir().unwrap();
        let v1_path = dir.path().join("v1.json");
        let v1 = SnapshotV1 { version: 1, owner: "owner", input: "scope", items: &[] };
        tokio::fs::write(&v1_path, serde_json::to_vec(&v1).unwrap()).await.unwrap();
        let loaded_v1 = read_scoped_snapshot(&v1_path, "owner", "scope").await.unwrap().unwrap();
        assert!(loaded_v1.items.is_empty());
        assert!(loaded_v1.programmes.is_empty());
        assert_eq!(loaded_v1.guide_channels, Vec::<PluginEpgChannel>::new());

        // v1 over 16 MiB is rejected
        let big_v1 = format!(
            "{{\"version\":1,\"owner\":\"owner\",\"input\":\"scope\",\"items\":[],\"pad\":\"{}\"}}",
            "a".repeat(MAX_SNAPSHOT_BYTES_V1)
        );
        tokio::fs::write(&v1_path, big_v1.as_bytes()).await.unwrap();
        assert!(read_scoped_snapshot(&v1_path, "owner", "scope").await.is_err());

        // v2 roundtrip preserves items, failover_group, programmes (with channel), and guide_channels
        let allowed = vec!["provider".to_string()];
        let output = normalize_v1_1(
            "owner",
            "target",
            "scope",
            &allowed,
            ReconcileResult {
                channels: vec![channel_v1_1("c1", "provider", "https://host/1", Some("Team.One"), Some("fg-1"))],
                programmes: vec![programme("team.one", 100, 200), programme("guide.one", 300, 400)],
                guide_channels: vec![guide_channel("Guide.One")],
            },
        )
        .unwrap();
        let v2_path = dir.path().join("v2.json");
        let v2_bytes = serialize_v2_snapshot("owner", "scope", &output).unwrap();
        tokio::fs::write(&v2_path, &v2_bytes).await.unwrap();
        let loaded_v2 = read_scoped_snapshot(&v2_path, "owner", "scope").await.unwrap().unwrap();
        assert_eq!(loaded_v2.items.len(), 1);
        assert_eq!(loaded_v2.items[0].header.failover_group.as_deref(), Some("fg-1"));
        assert_eq!(loaded_v2.guide_channels, output.guide_channels);
        assert_eq!(loaded_v2.programmes.len(), 2);
        assert_eq!(loaded_v2.programmes[0].get_transient_channel_id().as_ref(), "Team.One");
        assert_eq!(loaded_v2.programmes[0].sub_title.as_deref(), Some("Sub"));
        assert_eq!(loaded_v2.programmes[1].get_transient_channel_id().as_ref(), "Guide.One");

        // v2 between 16 MiB and 64 MiB succeeds; > 64 MiB fails
        let medium_v2 = format!(
            "{{\"version\":2,\"owner\":\"owner\",\"input\":\"scope\",\"items\":[],\"programmes\":[],\"guide_channels\":[{{\"id\":\"g1\",\"names\":[\"{}\"],\"icon\":null}}]}}",
            "b".repeat(MAX_SNAPSHOT_BYTES_V1 + 1024)
        );
        tokio::fs::write(&v2_path, medium_v2.as_bytes()).await.unwrap();
        assert!(read_scoped_snapshot(&v2_path, "owner", "scope").await.unwrap().is_some());

        let too_big_v2 = format!(
            "{{\"version\":2,\"owner\":\"owner\",\"input\":\"scope\",\"items\":[],\"programmes\":[],\"guide_channels\":[{{\"id\":\"g1\",\"names\":[\"{}\"],\"icon\":null}}]}}",
            "b".repeat(MAX_SNAPSHOT_BYTES_V2)
        );
        tokio::fs::write(&v2_path, too_big_v2.as_bytes()).await.unwrap();
        assert!(read_scoped_snapshot(&v2_path, "owner", "scope").await.is_err());
    }
}
