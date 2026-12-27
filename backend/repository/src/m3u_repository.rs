use super::playlist_mem_cache::PlaylistStorageState;
use crate::{
    bplustree::{
        get_file_path_for_db_index, BPlusTree, BPlusTreeBulkWriter, BPlusTreeMetadata, BPlusTreeQuery, BPlusTreeUpdate,
        IndexSnapshot,
    },
    error_macros::{cant_read_result, cant_write_result},
    m3u_playlist_iterator::M3uPlaylistM3uTextIterator,
    playlist_backend::{ensure_storage_path, iter_raw_playlist, M3u, PlaylistBackend},
    playlist_repository::get_input_m3u_playlist_file_path,
    storage::{
        build_input_storage_path, existing_file_identity, file_digest, get_input_storage_path, get_target_storage_path,
        lock_regular_target_exports, FileIdentity,
    },
    storage_const,
    strm_repository::target_manages_strm_file,
    xtream_repository::{
        target_publish::{publish_ordinary_m3u_exports, TargetFileReplacement},
        CategoryKey,
    },
    LockedReceiverStream,
};
use indexmap::IndexMap;
use log::warn;
use serde::{Deserialize, Serialize};
use shared::{
    concat_string,
    error::{str_to_io_error, string_to_io_error, TuliproxError},
    model::{
        ConfigTargetOptions, LiveStreamProperties, M3uPlaylistItem, PlaylistGroup, PlaylistItem, StreamProperties,
        XtreamCluster,
    },
    utils::{m3u_flussonic_live_file_index_key, m3u_stream_url_identity, PROVIDER_SCHEME_PREFIX},
};
use std::{
    collections::{HashMap, HashSet},
    io::{self, BufWriter, Error, Write},
    path::{Path, PathBuf},
    sync::Arc,
};
use tokio::task;
use tuliprox_core::{
    model::{AppConfig, Config, ConfigInput, ConfigTarget, M3uTargetOutput, ProxyUserCredentials, SourcesConfig},
    utils::file_exists_async,
};

const M3U_TEXT_HEADER: &[u8] = b"#EXTM3U\n";

pub(crate) const ITEM_STREAM_BATCH_ITEMS: usize = 512;
const ITEM_STREAM_CHANNEL_CAPACITY: usize = 4;

/// Groups a converted item iterator into bounded batches for a writer task.
pub(crate) fn item_batches<T>(mut items: impl Iterator<Item = T>) -> impl Iterator<Item = Vec<T>> {
    std::iter::from_fn(move || {
        let mut batch = Vec::with_capacity(ITEM_STREAM_BATCH_ITEMS);
        for _ in 0..ITEM_STREAM_BATCH_ITEMS {
            match items.next() {
                Some(item) => batch.push(item),
                None => break,
            }
        }
        if batch.is_empty() {
            None
        } else {
            Some(batch)
        }
    })
}

pub(crate) type ItemStreamSender<T> = tokio::sync::mpsc::Sender<Option<Vec<T>>>;
pub(crate) type ItemStreamReceiver<T> = tokio::sync::mpsc::Receiver<Option<Vec<T>>>;

pub(crate) fn item_stream_channel<T>() -> (ItemStreamSender<T>, ItemStreamReceiver<T>) {
    tokio::sync::mpsc::channel(ITEM_STREAM_CHANNEL_CAPACITY)
}

/// Feeds batches to a consumer while it runs. A `None` batch ends the
/// stream normally; a closed channel without it aborts the consumer, so
/// a cancelled caller never publishes a partial result.
pub(crate) async fn run_item_stream<T, O>(
    tx: ItemStreamSender<T>,
    batches: impl Iterator<Item = Vec<T>>,
    mut consumer: std::pin::Pin<Box<dyn std::future::Future<Output = O> + Send>>,
) -> O {
    for batch in batches {
        tokio::select! {
            sent = tx.send(Some(batch)) => {
                if sent.is_err() {
                    break;
                }
            }
            output = &mut consumer => return output,
        }
    }
    let _ = tx.send(None).await;
    consumer.await
}

pub fn m3u_get_file_path_for_db(target_path: &Path) -> PathBuf {
    target_path.join(storage_const::PATH_M3U).join(concat_string!(
        storage_const::FILE_M3U,
        ".",
        storage_const::FILE_SUFFIX_DB
    ))
}

pub fn m3u_get_epg_file_path_for_target(target_path: &Path) -> PathBuf {
    target_path.join(storage_const::PATH_M3U).join(concat_string!("epg.", storage_const::FILE_SUFFIX_DB))
}

#[inline]
pub fn m3u_get_storage_path(cfg: &Config, target_name: &str) -> Option<PathBuf> { M3u::storage_path(cfg, target_name) }

#[inline]
pub async fn ensure_m3u_storage_path(cfg: &Config, target_name: &str) -> Result<PathBuf, TuliproxError> {
    ensure_storage_path::<M3u>(cfg, target_name).await
}

fn provider_m3u_filename(path: &Path) -> PathBuf {
    let stem = path.file_stem().map(|s| s.to_string_lossy()).unwrap_or_default();
    let extension = path.extension().map(|ext| ext.to_string_lossy());
    let new_name = match extension {
        Some(ext) if !ext.is_empty() => concat_string!(&stem, "_provider.", &ext),
        _ => concat_string!(&stem, "_provider"),
    };
    path.with_file_name(new_name)
}

fn m3u_text_filename(config: &Config, output: &M3uTargetOutput) -> Option<PathBuf> {
    tuliprox_core::utils::get_file_path(&config.storage_dir, output.filename.as_deref().map(PathBuf::from))
}

struct M3uExportPath<'a> {
    path: &'a Path,
    file: Option<FileIdentity>,
    parent: Option<FileIdentity>,
}

impl<'a> M3uExportPath<'a> {
    fn new(path: &'a Path) -> io::Result<Self> {
        let parent = path.parent().and_then(|parent| existing_file_identity(parent).ok().flatten());
        Ok(Self { path, file: existing_file_identity(path)?, parent })
    }

    fn aliases(&self, other: &Path) -> bool {
        self.path == other
            || (self.file.is_some() && existing_file_identity(other).is_ok_and(|file| file == self.file))
            || (self.path.file_name() == other.file_name()
                && self.parent.is_some()
                && other.parent().and_then(|parent| existing_file_identity(parent).ok().flatten()) == self.parent)
    }
}

fn conflicting_export_target(
    candidate: &M3uExportPath<'_>,
    sources: &SourcesConfig,
    config: &Config,
    target_name: &str,
    is_companion: bool,
    replacement: bool,
) -> io::Result<Option<String>> {
    for source in &sources.sources {
        for target in &source.targets {
            let same_target = target.name == target_name;
            let storage = get_target_storage_path(config, &target.name);
            if let Some(filename) = target.get_m3u_output().and_then(|output| m3u_text_filename(config, output)) {
                if (!same_target || is_companion) && candidate.aliases(&filename) {
                    return Ok(Some(target.name.clone()));
                }
                if !same_target {
                    let companion = provider_m3u_filename(&filename);
                    if candidate.aliases(&companion) {
                        let provider_active = sources.inputs.iter().any(|input| {
                            input.url.starts_with(PROVIDER_SCHEME_PREFIX) && source.inputs.contains(&input.name)
                        });
                        if provider_active {
                            return Ok(Some(target.name.clone()));
                        }
                        let legacy_owner = if let Some(storage) = &storage {
                            matches!(
                                provider_export_state(
                                    &companion,
                                    &m3u_get_file_path_for_db(storage),
                                    target.options.as_ref(),
                                    ProviderExportOwnership::Verify,
                                )?,
                                ProviderExportState::Owned(_)
                            )
                        } else {
                            false
                        };
                        if legacy_owner {
                            return Ok(Some(target.name.clone()));
                        }
                    }
                }
            }
            if let Some(storage) = &storage {
                if target.plugin_outputs().any(|plugin| candidate.aliases(&storage.join(plugin.file_name()))) {
                    return Ok(Some(target.name.clone()));
                }
                if replacement
                    && !same_target
                    && candidate.file.as_ref().map_or(Ok(false), |identity| {
                        target_manages_strm_file(config, target, storage, candidate.path, identity)
                    })?
                {
                    return Ok(Some(target.name.clone()));
                }
            }
        }
    }
    Ok(None)
}

/// Check export ownership and record the existing M3U path identity for replacement.
async fn checked_m3u_text_paths(
    app: &AppConfig,
    config: Arc<Config>,
    target: &ConfigTarget,
    filename: PathBuf,
    provider_active: bool,
    replacement: bool,
    token: uuid::fmt::Simple,
) -> Result<(TargetFileReplacement, Option<PathBuf>), TuliproxError> {
    let target_name = target.name.clone();
    let sources = app.sources.load_full();
    task::spawn_blocking(move || {
        let mut main = TargetFileReplacement::staged_file(&filename, token);
        if replacement {
            let read_error = |err| cant_read_result!(RepositoryM3u, "text export", &filename, err);
            let candidate = M3uExportPath::new(&filename).map_err(read_error)?;
            if let Some(owner) = conflicting_export_target(&candidate, &sources, &config, &target_name, false, true)
                .map_err(read_error)?
            {
                return Err(TuliproxError::RepositoryM3u(format!(
                    "M3U export path {} is also used by target '{owner}'",
                    filename.display()
                )));
            }
            main.expect_previous_identity(candidate.file);
        }
        let path = provider_m3u_filename(&filename);
        let read_error = |err| cant_read_result!(RepositoryM3u, "provider export", &path, err);
        let candidate = M3uExportPath::new(&path).map_err(read_error)?;
        if candidate.file.is_none() && !provider_active {
            return Ok((main, None));
        }
        match conflicting_export_target(&candidate, &sources, &config, &target_name, true, replacement)
            .map_err(read_error)?
        {
            Some(owner) if provider_active => Err(TuliproxError::RepositoryM3u(format!(
                "Provider M3U export path {} is also used by target '{owner}'",
                path.display()
            ))),
            Some(_) => Ok((main, None)),
            None => Ok((main, Some(path))),
        }
    })
    .await
    .map_err(|err| TuliproxError::RepositoryM3u(format!("Failed to check M3U export paths: {err}")))?
}

#[derive(Serialize, Deserialize)]
struct ProviderExportOwner {
    path: PathBuf,
    digest: String,
}

enum ProviderExportState {
    Missing,
    Owned(blake3::Hash),
    Unverified,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ProviderExportOwnership {
    Verify,
    AdoptLegacy,
}

fn provider_export_owner_path(database: &Path) -> PathBuf { database.with_file_name("provider-export.json") }

fn provider_export_state(
    path: &Path,
    database: &Path,
    target_options: Option<&ConfigTargetOptions>,
    ownership: ProviderExportOwnership,
) -> io::Result<ProviderExportState> {
    use ProviderExportState::{Missing, Owned, Unverified};
    match path.symlink_metadata() {
        Ok(metadata) if metadata.is_file() => {}
        Ok(_) => return Ok(Unverified),
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Missing),
        Err(error) => return Err(error),
    }
    let actual = file_digest(path)?;
    match std::fs::read(provider_export_owner_path(database)) {
        Ok(bytes) => {
            let owner: ProviderExportOwner = serde_json::from_slice(&bytes)?;
            return Ok(if owner.path == path && owner.digest == actual.to_hex().as_str() {
                Owned(actual)
            } else {
                Unverified
            });
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error),
    }

    // Ordinary updates historically overwrote this target's companion path.
    if ownership == ProviderExportOwnership::AdoptLegacy {
        return Ok(Owned(actual));
    }

    // Legacy exports predate the ownership record. Only an exact reproduction of the
    // target database with unresolved provider URLs establishes ownership here.
    if !database.try_exists()? {
        return Ok(Unverified);
    }
    let index = crate::get_file_path_for_db_index(database);
    let entries =
        crate::open_playlist_reader::<u32, M3uPlaylistItem, u32>(database, &index, None).map_err(io::Error::other)?;
    let mut expected = blake3::Hasher::new();
    expected.update(M3U_TEXT_HEADER);
    let mut has_provider_url = false;
    for entry in entries {
        let (_, item) = entry?;
        has_provider_url |= m3u_effective_url(&item).starts_with(PROVIDER_SCHEME_PREFIX);
        expected.update(item.to_m3u(target_options, false).as_bytes()).update(b"\n");
    }
    Ok(if has_provider_url && expected.finalize() == actual { Owned(actual) } else { Unverified })
}

fn temp_m3u_filename(path: &Path) -> PathBuf {
    let file_name = path.file_name().map(|n| n.to_string_lossy()).unwrap_or_default();
    path.with_file_name(format!("{file_name}.tmp"))
}

struct M3uTextSink {
    writer: BufWriter<std::fs::File>,
    path: PathBuf,
}

impl M3uTextSink {
    fn create(path: &Path, private_staging: bool) -> Result<Self, TuliproxError> {
        let mut options = std::fs::OpenOptions::new();
        options.write(true);
        if private_staging {
            options.create_new(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                options.mode(0o600);
            }
        } else {
            options.create(true).truncate(true);
        }
        let file = options.open(path).map_err(|err| {
            TuliproxError::RepositoryM3u(format!("Can't write m3u plain playlist {} - {err}", path.display()))
        })?;
        // Larger buffer for sequential writes to reduce syscalls.
        Ok(Self { writer: BufWriter::with_capacity(256 * 1024, file), path: path.to_path_buf() })
    }

    fn write_header(&mut self) -> Result<(), TuliproxError> {
        self.writer.write_all(M3U_TEXT_HEADER).map_err(|err| {
            TuliproxError::RepositoryM3u(format!("Failed to write header to {} - {err}", self.path.display()))
        })
    }

    fn write_line(&mut self, line: &str) -> Result<(), TuliproxError> {
        self.writer.write_all(line.as_bytes()).map_err(|err| {
            TuliproxError::RepositoryM3u(format!("Failed to write entry to {} - {err}", self.path.display()))
        })?;
        self.writer.write_all(b"\n").map_err(|err| {
            TuliproxError::RepositoryM3u(format!("Failed to write newline to {} - {err}", self.path.display()))
        })
    }

    fn finish(mut self) -> Result<(), TuliproxError> {
        self.writer
            .flush()
            .map_err(|err| TuliproxError::RepositoryM3u(format!("Failed to flush {} - {err}", self.path.display())))
    }
}

/// Streaming text export state for one playlist write. Dropping an
/// unfinished writer removes the atomic temporary file; staged files
/// stay owned by their replacements until those drop.
struct M3uTextWriter {
    main: Option<M3uTextSink>,
    provider: Option<M3uTextSink>,
    atomic: Option<(PathBuf, PathBuf)>,
}

impl M3uTextWriter {
    fn new_atomic(filename: &Path) -> Result<Self, TuliproxError> {
        let tmp_path = temp_m3u_filename(filename);
        let mut main = M3uTextSink::create(&tmp_path, false)?;
        main.write_header()?;
        Ok(Self { main: Some(main), provider: None, atomic: Some((tmp_path, filename.to_path_buf())) })
    }

    fn new_staged(
        main_path: &Path,
        main_private: bool,
        provider: Option<(&Path, bool)>,
    ) -> Result<Self, TuliproxError> {
        let mut main = M3uTextSink::create(main_path, main_private)?;
        main.write_header()?;
        let provider_sink = match provider {
            Some((path, private)) => {
                let mut sink = M3uTextSink::create(path, private)?;
                sink.write_header()?;
                Some(sink)
            }
            None => None,
        };
        Ok(Self { main: Some(main), provider: provider_sink, atomic: None })
    }

    fn write_item(
        &mut self,
        item: &M3uPlaylistItem,
        target_options: Option<&ConfigTargetOptions>,
        provider_inputs: &HashMap<Arc<str>, Arc<ConfigInput>>,
    ) -> Result<(), TuliproxError> {
        if let Some(provider) = &mut self.provider {
            provider.write_line(&item.to_m3u(target_options, false))?;
        }
        if let Some(main) = &mut self.main {
            let line = if provider_inputs.is_empty() {
                item.to_m3u(target_options, false)
            } else {
                resolved_m3u_line(item, target_options, provider_inputs)?
            };
            main.write_line(&line)?;
        }
        Ok(())
    }

    fn finish(
        mut self,
        provider_published: Option<&Path>,
        owner_published: Option<&Path>,
        owner_staging: Option<&Path>,
    ) -> Result<(), TuliproxError> {
        if let Some(main) = self.main.take() {
            main.finish()?;
        }
        if let Some(provider) = self.provider.take() {
            let staging = provider.path.clone();
            provider.finish()?;
            if let (Some(published), Some(owner_path), Some(owner_stage)) =
                (provider_published, owner_published, owner_staging)
            {
                let digest = file_digest(&staging)
                    .map_err(|err| cant_read_result!(RepositoryM3u, "staged provider export", &published, err))?;
                let bytes = serde_json::to_vec(&ProviderExportOwner {
                    path: published.to_path_buf(),
                    digest: digest.to_hex().to_string(),
                })
                .map_err(|err| cant_write_result!(RepositoryM3u, "provider export owner", &owner_path, err))?;
                std::fs::write(owner_stage, bytes)
                    .map_err(|err| cant_write_result!(RepositoryM3u, "provider export owner", &owner_path, err))?;
            }
        }
        if let Some((tmp_path, filename)) = self.atomic.take() {
            std::fs::rename(&tmp_path, &filename).map_err(|err| {
                TuliproxError::RepositoryM3u(format!("Failed to replace {} - {err}", filename.display()))
            })?;
        }
        Ok(())
    }
}

impl Drop for M3uTextWriter {
    fn drop(&mut self) {
        if let Some((tmp_path, _)) = &self.atomic {
            let _ = std::fs::remove_file(tmp_path);
        }
    }
}

fn replace_m3u_url_line(line: &mut String, url: &str) {
    let trimmed = line.trim_end_matches(|c: char| c == '\n' || c.is_whitespace());
    let mut rebuilt = if let Some((meta, _old_url)) = trimmed.rsplit_once('\n') {
        // Preserve metadata line and a single newline separator.
        let mut out = String::with_capacity(meta.len() + 1 + url.len());
        out.push_str(meta);
        out.push('\n');
        out
    } else {
        let mut out = String::with_capacity(trimmed.len() + 1 + url.len());
        out.push_str(trimmed);
        out.push('\n');
        out
    };

    rebuilt.push_str(url);
    *line = rebuilt;
}

fn m3u_provider_inputs(app_config: &AppConfig, target: &ConfigTarget) -> HashMap<Arc<str>, Arc<ConfigInput>> {
    let sources = app_config.sources.load();
    if let Some(source) = sources.sources.iter().find(|source| source.targets.iter().any(|t| t.name == target.name)) {
        sources
            .inputs
            .iter()
            .filter(|input| input.url.starts_with(PROVIDER_SCHEME_PREFIX))
            .filter(|input| source.inputs.contains(&input.name))
            .map(|input| (Arc::clone(&input.name), Arc::clone(input)))
            .collect()
    } else {
        HashMap::new()
    }
}

fn m3u_effective_url(item: &M3uPlaylistItem) -> &str {
    if item.t_stream_url.is_empty() {
        &item.url
    } else {
        &item.t_stream_url
    }
}

fn resolved_m3u_line(
    m3u: &M3uPlaylistItem,
    target_options: Option<&ConfigTargetOptions>,
    provider_input_by_name: &HashMap<Arc<str>, Arc<ConfigInput>>,
) -> Result<String, TuliproxError> {
    let effective_url = m3u_effective_url(m3u);
    if !effective_url.starts_with(PROVIDER_SCHEME_PREFIX) {
        return Ok(m3u.to_m3u(target_options, false));
    }

    let input = provider_input_by_name.get(&m3u.input_name).ok_or_else(|| {
        TuliproxError::RepositoryM3u(format!("Input '{}' not found for provider URL resolution", m3u.input_name))
    })?;

    let resolved = input.resolve_url(effective_url)?;
    if resolved.as_ref() == effective_url {
        return Ok(m3u.to_m3u(target_options, false));
    }

    let mut line = m3u.to_m3u(target_options, false);
    replace_m3u_url_line(&mut line, resolved.as_ref());
    Ok(line)
}

fn m3u_converted_items(playlist: &[PlaylistGroup]) -> impl Iterator<Item = M3uPlaylistItem> + '_ {
    playlist
        .iter()
        .flat_map(|group| &group.channels)
        .filter(|item| !item.header.item_type.is_series_info())
        .map(M3uPlaylistItem::from)
}

enum M3uTextMode {
    None,
    Atomic {
        filename: PathBuf,
    },
    Staged {
        main_staging: PathBuf,
        main_private: bool,
        provider_staging: Option<PathBuf>,
        provider_private: bool,
        provider_published: Option<PathBuf>,
        owner_published: Option<PathBuf>,
        owner_staging: Option<PathBuf>,
        files: Vec<TargetFileReplacement>,
        filename: PathBuf,
    },
}

struct M3uTextPlan {
    mode: M3uTextMode,
    provider_inputs: HashMap<Arc<str>, Arc<ConfigInput>>,
    signed_inputs: Arc<HashSet<Arc<str>>>,
    target_options: Option<ConfigTargetOptions>,
    warn_signed_skip: bool,
}

impl M3uTextPlan {
    fn text_writer(&self) -> Result<Option<M3uTextWriter>, TuliproxError> {
        match &self.mode {
            M3uTextMode::None => Ok(None),
            M3uTextMode::Atomic { filename } => Ok(Some(M3uTextWriter::new_atomic(filename)?)),
            M3uTextMode::Staged { main_staging, main_private, provider_staging, provider_private, .. } => {
                Ok(Some(M3uTextWriter::new_staged(
                    main_staging,
                    *main_private,
                    provider_staging.as_deref().map(|path| (path, *provider_private)),
                )?))
            }
        }
    }
}

enum ProviderExportDecision {
    Absent,
    RemoveOwned(blake3::Hash),
    Write(Option<blake3::Hash>),
}

async fn plan_provider_export(
    path: &Path,
    database: &Path,
    target_options: Option<&ConfigTargetOptions>,
    ownership: ProviderExportOwnership,
    provider_inputs_empty: bool,
) -> Result<ProviderExportDecision, TuliproxError> {
    let (path_clone, database_clone, options) = (path.to_path_buf(), database.to_path_buf(), target_options.cloned());
    let previous =
        task::spawn_blocking(move || provider_export_state(&path_clone, &database_clone, options.as_ref(), ownership))
            .await
            .map_err(|err| cant_read_result!(RepositoryM3u, "provider export", &path, err))?
            .map_err(|err| cant_read_result!(RepositoryM3u, "provider export", &path, err))?;
    Ok(if provider_inputs_empty {
        match previous {
            ProviderExportState::Owned(digest) => ProviderExportDecision::RemoveOwned(digest),
            _ => ProviderExportDecision::Absent,
        }
    } else {
        match previous {
            ProviderExportState::Missing => ProviderExportDecision::Write(None),
            ProviderExportState::Owned(digest) => ProviderExportDecision::Write(Some(digest)),
            ProviderExportState::Unverified => {
                return Err(TuliproxError::RepositoryM3u(format!(
                    "Cannot verify ownership of provider M3U: {}",
                    path.display()
                )));
            }
        }
    })
}

async fn plan_m3u_text_ordinary(
    app: &AppConfig,
    target: &ConfigTarget,
    target_output: &M3uTargetOutput,
    database: &Path,
) -> Result<M3uTextPlan, TuliproxError> {
    let cfg = app.config.load_full();
    let base = M3uTextPlan {
        mode: M3uTextMode::None,
        provider_inputs: m3u_provider_inputs(app, target),
        signed_inputs: app.signed_input_names(),
        target_options: target.options.clone(),
        warn_signed_skip: true,
    };
    let Some(filename) = m3u_text_filename(&cfg, target_output) else {
        return Ok(base);
    };
    if base.provider_inputs.is_empty() {
        return Ok(M3uTextPlan { mode: M3uTextMode::Atomic { filename }, ..base });
    }
    let token = uuid::Uuid::new_v4().simple();
    let (text_replacement, provider_path) =
        checked_m3u_text_paths(app, cfg, target, filename.clone(), true, false, token).await?;
    let mut files = Vec::new();
    let (provider_staging, provider_published, owner_published, owner_staging) = if let Some(path) = &provider_path {
        match plan_provider_export(
            path,
            database,
            base.target_options.as_ref(),
            ProviderExportOwnership::AdoptLegacy,
            false,
        )
        .await?
        {
            ProviderExportDecision::Write(digest) => {
                let mut provider = TargetFileReplacement::staged_file(path, token);
                provider.expect_previous_file(digest);
                let provider_staging = provider.staging_path().to_path_buf();
                let owner_path = provider_export_owner_path(database);
                let owner = TargetFileReplacement::staged_file(&owner_path, token);
                let owner_staging = owner.staging_path().to_path_buf();
                files.push(provider);
                files.push(owner);
                (Some(provider_staging), Some(path.clone()), Some(owner_path), Some(owner_staging))
            }
            _ => (None, None, None, None),
        }
    } else {
        (None, None, None, None)
    };
    let main_staging = text_replacement.staging_path().to_path_buf();
    files.push(text_replacement);
    Ok(M3uTextPlan {
        mode: M3uTextMode::Staged {
            main_staging,
            main_private: false,
            provider_staging,
            provider_private: false,
            provider_published,
            owner_published,
            owner_staging,
            files,
            filename,
        },
        ..base
    })
}

/// Stores a converted item list in virtual-id order. Test reference
/// for the streaming writers; production writes stream through
/// `BPlusTreeBulkWriter` instead.
#[cfg(test)]
fn store_m3u_tree(path: &Path, mut items: Vec<M3uPlaylistItem>) -> (bool, Result<(), TuliproxError>) {
    items.sort_by_key(|item| item.virtual_id.get());
    items.dedup_by(|next, kept| {
        if next.virtual_id.get() == kept.virtual_id.get() {
            std::mem::swap(kept, next);
            true
        } else {
            false
        }
    });
    let (committed, result) = BPlusTree::store_sorted_with_index_published(
        path,
        BPlusTreeMetadata::Empty,
        items.into_iter().map(|item| (item.virtual_id.get(), item)),
        |item| item.source_ordinal,
    );
    (committed, result.map_err(|err| cant_write_result!(RepositoryM3u, "m3u", path, err)).map(|_| ()))
}

/// Runs the ordinary M3U write in a blocking task: stream items into
/// the text export and the database spool, publish the text export,
/// then finish the database. An abort drops the spool writer and any
/// staged text without touching the published files.
fn run_m3u_ordinary_consumer(
    plan: M3uTextPlan,
    database: &Path,
    mut rx: ItemStreamReceiver<M3uPlaylistItem>,
) -> (bool, Result<(), TuliproxError>) {
    let mut writer = match BPlusTreeBulkWriter::<u32, M3uPlaylistItem>::try_new(database) {
        Ok(writer) => writer,
        Err(err) => return (false, Err(cant_write_result!(RepositoryM3u, "m3u", &database, err))),
    };
    let mut text = match plan.text_writer() {
        Ok(text) => text,
        Err(err) => return (false, Err(err)),
    };
    let mut skipped = 0usize;
    loop {
        match rx.blocking_recv() {
            Some(Some(batch)) => {
                for item in &batch {
                    // The static file has no viewer to sign for, so items of a signed input stay out of it.
                    if plan.signed_inputs.contains(&item.input_name) {
                        skipped += 1;
                    } else if let Some(text_writer) = &mut text {
                        if let Err(err) =
                            text_writer.write_item(item, plan.target_options.as_ref(), &plan.provider_inputs)
                        {
                            return (false, Err(err));
                        }
                    }
                    if let Err(err) = writer.push(item.virtual_id.get(), item) {
                        return (false, Err(cant_write_result!(RepositoryM3u, "m3u", &database, err)));
                    }
                }
            }
            Some(None) => break,
            None => {
                return (
                    false,
                    Err(TuliproxError::RepositoryM3u(format!(
                        "failed to write m3u playlist: {} - stream closed before completion",
                        database.display()
                    ))),
                );
            }
        }
    }
    if plan.warn_signed_skip && skipped > 0 {
        warn!("Signed redirect input(s): {skipped} item(s) left out of the static M3U file");
    }
    let M3uTextPlan { mode, .. } = plan;
    match mode {
        M3uTextMode::None => {}
        M3uTextMode::Atomic { .. } => {
            if let Some(text_writer) = text.take() {
                if let Err(err) = text_writer.finish(None, None, None) {
                    return (false, Err(err));
                }
            }
        }
        M3uTextMode::Staged { provider_published, owner_published, owner_staging, mut files, filename, .. } => {
            if let Some(text_writer) = text.take() {
                if let Err(err) = text_writer.finish(
                    provider_published.as_deref(),
                    owner_published.as_deref(),
                    owner_staging.as_deref(),
                ) {
                    return (false, Err(err));
                }
            }
            if let Err(err) = publish_ordinary_m3u_exports(&mut files) {
                return (false, Err(cant_write_result!(RepositoryM3u, "text export", &filename, err)));
            }
        }
    }
    let (committed, result) = writer.finish_with_index(BPlusTreeMetadata::Empty, |item| item.source_ordinal);
    (committed, result.map_err(|err| cant_write_result!(RepositoryM3u, "m3u", &database, err)).map(|_| ()))
}

enum M3uDbSink {
    Bulk(BPlusTreeBulkWriter<u32, M3uPlaylistItem>),
    Tree(BPlusTree<u32, M3uPlaylistItem>),
}

/// Runs the staged M3U write: stream items into the staged text exports
/// and either the staged database spool or the memory-cache tree.
fn run_m3u_stage_consumer(
    plan: M3uTextPlan,
    staging: &Path,
    use_memory_cache: bool,
    mut rx: ItemStreamReceiver<M3uPlaylistItem>,
) -> Result<Option<BPlusTree<u32, M3uPlaylistItem>>, TuliproxError> {
    let mut text = plan.text_writer()?;
    let mut sink = if use_memory_cache {
        M3uDbSink::Tree(BPlusTree::new())
    } else {
        M3uDbSink::Bulk(
            BPlusTreeBulkWriter::try_new(staging)
                .map_err(|err| cant_write_result!(RepositoryM3u, "m3u", &staging, err))?,
        )
    };
    loop {
        match rx.blocking_recv() {
            Some(Some(batch)) => {
                for item in batch {
                    if !plan.signed_inputs.contains(&item.input_name) {
                        if let Some(text_writer) = &mut text {
                            text_writer.write_item(&item, plan.target_options.as_ref(), &plan.provider_inputs)?;
                        }
                    }
                    match &mut sink {
                        M3uDbSink::Bulk(writer) => writer
                            .push(item.virtual_id.get(), &item)
                            .map_err(|err| cant_write_result!(RepositoryM3u, "m3u", &staging, err))?,
                        M3uDbSink::Tree(tree) => {
                            tree.insert(item.virtual_id.get(), item);
                        }
                    }
                }
            }
            Some(None) => break,
            None => {
                return Err(TuliproxError::RepositoryM3u("M3U staging stream closed before completion".to_string()));
            }
        }
    }
    let M3uTextPlan { mode, .. } = plan;
    if let Some(text_writer) = text.take() {
        let (provider_published, owner_published, owner_staging) = match &mode {
            M3uTextMode::Staged { provider_published, owner_published, owner_staging, .. } => {
                (provider_published.as_deref(), owner_published.as_deref(), owner_staging.as_deref())
            }
            _ => (None, None, None),
        };
        text_writer.finish(provider_published, owner_published, owner_staging)?;
    }
    match sink {
        M3uDbSink::Tree(mut tree) => {
            tree.store_with_index(staging, |item| item.source_ordinal)
                .map_err(|err| cant_write_result!(RepositoryM3u, "m3u", &staging, err))?;
            Ok(Some(tree))
        }
        M3uDbSink::Bulk(writer) => {
            writer
                .finish_with_index(BPlusTreeMetadata::Empty, |item| item.source_ordinal)
                .1
                .map_err(|err| cant_write_result!(RepositoryM3u, "m3u", &staging, err))?;
            Ok(None)
        }
    }
}

pub async fn m3u_write_playlist(
    cfg: &AppConfig,
    target: &ConfigTarget,
    target_output: &M3uTargetOutput,
    target_path: &Path,
    new_playlist: &[PlaylistGroup],
    allow_empty_publication: bool,
) -> Result<(), TuliproxError> {
    m3u_write_playlist_tracked(cfg, target, target_output, target_path, new_playlist, allow_empty_publication, None)
        .await
        .1
}

/// Writes the playlist and reports whether the database was
/// committed, next to the write result: children that fail after
/// the rename (for example the sorted-index publish) still report
/// `true` alongside the error. An empty playlist the caller may not
/// publish keeps the old database and reports `false`, so
/// publication markers never claim a lineup that was never written.
pub(crate) async fn m3u_write_playlist_tracked(
    cfg: &AppConfig,
    target: &ConfigTarget,
    target_output: &M3uTargetOutput,
    target_path: &Path,
    new_playlist: &[PlaylistGroup],
    allow_empty_publication: bool,
    publication: Option<&crate::playlist_repository::OrdinaryPublication>,
) -> (bool, Result<(), TuliproxError>) {
    if new_playlist.is_empty() && !allow_empty_publication {
        return (false, Ok(()));
    }

    let config = cfg.config.load();
    if let Err(err) = ensure_m3u_storage_path(&config, target.name.as_str()).await {
        return (false, Err(err));
    }

    let m3u_path = m3u_get_file_path_for_db(target_path);

    let ownership = if target_output.filename.is_some() { Some(lock_regular_target_exports(cfg).await) } else { None };
    let file_lock = cfg.file_locks.write_lock(&m3u_path).await;
    if let Err(err) = crate::playlist_repository::OrdinaryPublication::begin(publication) {
        return (false, Err(err));
    }
    let plan = match plan_m3u_text_ordinary(cfg, target, target_output, &m3u_path).await {
        Ok(plan) => plan,
        Err(err) => return (false, Err(err)),
    };
    let (tx, rx) = item_stream_channel();
    let m3u_path_clone = m3u_path.clone();

    // Keep both locks with the writer across text export and database publication.
    let consumer = task::spawn_blocking(move || {
        let _guards = (ownership, file_lock);
        run_m3u_ordinary_consumer(plan, &m3u_path_clone, rx)
    });
    let outcome = run_item_stream(tx, item_batches(m3u_converted_items(new_playlist)), Box::pin(consumer)).await;
    match outcome {
        Ok(outcome) => outcome,
        Err(err) => (
            false,
            Err(TuliproxError::RepositoryM3u(format!("failed to write m3u playlist: {} - {err}", m3u_path.display()))),
        ),
    }
}

pub(crate) async fn stage_m3u_playlist(
    app: &AppConfig,
    target: &ConfigTarget,
    output: &M3uTargetOutput,
    target_path: &Path,
    playlist: &[PlaylistGroup],
    token: uuid::fmt::Simple,
) -> Result<(Option<crate::PlaylistM3uStorage>, Vec<TargetFileReplacement>), TuliproxError> {
    let config = app.config.load_full();
    ensure_m3u_storage_path(&config, &target.name).await?;
    let database = m3u_get_file_path_for_db(target_path);
    let staging = database.with_file_name(format!(".m3u-replace-{token}.db"));
    let mut files = vec![
        TargetFileReplacement::database(&database, &staging, token)
            .map_err(|err| cant_write_result!(RepositoryM3u, "staging", &staging, err))?,
        TargetFileReplacement::new(
            &crate::get_file_path_for_db_index(&database),
            Some(&crate::get_file_path_for_db_index(&staging)),
            token,
        ),
    ];
    let provider_inputs = m3u_provider_inputs(app, target);
    let signed_inputs = app.signed_input_names();
    let use_memory_cache = target.use_memory_cache;
    let mut plan = M3uTextPlan {
        mode: M3uTextMode::None,
        provider_inputs,
        signed_inputs,
        target_options: target.options.clone(),
        warn_signed_skip: false,
    };
    if let Some(filename) = m3u_text_filename(&config, output) {
        let (text_replacement, provider_filename) = checked_m3u_text_paths(
            app,
            config,
            target,
            filename.clone(),
            !plan.provider_inputs.is_empty(),
            true,
            token,
        )
        .await?;
        let main_private = text_replacement.expects_existing_file();
        let main_staging = text_replacement.staging_path().to_path_buf();
        let (provider_staging, provider_private, provider_published, owner_published, owner_staging) =
            if let Some(path) = &provider_filename {
                let owner_path = provider_export_owner_path(&database);
                match plan_provider_export(
                    path,
                    &database,
                    plan.target_options.as_ref(),
                    ProviderExportOwnership::Verify,
                    plan.provider_inputs.is_empty(),
                )
                .await?
                {
                    ProviderExportDecision::RemoveOwned(digest) => {
                        let mut removal = TargetFileReplacement::new(path, None, token);
                        removal.expect_previous_file(Some(digest));
                        files.push(removal);
                        files.push(TargetFileReplacement::new(&owner_path, None, token));
                        (None, false, None, None, None)
                    }
                    ProviderExportDecision::Write(digest) => {
                        let mut provider = TargetFileReplacement::staged_file(path, token);
                        provider.expect_previous_file(digest);
                        let provider_private = provider.expects_existing_file();
                        let provider_staging = provider.staging_path().to_path_buf();
                        let owner = TargetFileReplacement::staged_file(&owner_path, token);
                        let owner_staging = owner.staging_path().to_path_buf();
                        files.push(provider);
                        files.push(owner);
                        (
                            Some(provider_staging),
                            provider_private,
                            Some(path.clone()),
                            Some(owner_path),
                            Some(owner_staging),
                        )
                    }
                    ProviderExportDecision::Absent => (None, false, None, None, None),
                }
            } else {
                (None, false, None, None, None)
            };
        plan.mode = M3uTextMode::Staged {
            main_staging,
            main_private,
            provider_staging,
            provider_private,
            provider_published,
            owner_published,
            owner_staging,
            files: Vec::new(),
            filename,
        };
        files.push(text_replacement);
    }
    let (tx, rx) = item_stream_channel();
    let staging_clone = staging.clone();
    // Let an in-flight text or database write finish before its file owners can drop.
    // The memory cache keeps the tree anyway, so that path builds it once and stores it.
    let consumer = crate::xtream_repository::target_publish::write_target_staging(files, move || {
        run_m3u_stage_consumer(plan, &staging_clone, use_memory_cache, rx)
    });
    let (files, tree) = run_item_stream(tx, item_batches(m3u_converted_items(playlist)), Box::pin(consumer)).await?;
    Ok((tree, files))
}

pub async fn m3u_load_rewrite_playlist(
    cfg: &AppConfig,
    target: &ConfigTarget,
    user: &ProxyUserCredentials,
    player_api_path: Option<String>,
) -> Result<M3uPlaylistM3uTextIterator, TuliproxError> {
    M3uPlaylistM3uTextIterator::new(cfg, target, user, player_api_path).await
}

pub async fn m3u_get_item_for_stream_id(
    stream_id: u32,
    app_config: &AppConfig,
    playlists: &PlaylistStorageState,
    target: &ConfigTarget,
) -> Result<M3uPlaylistItem, Error> {
    if stream_id == 0 {
        return Err(str_to_io_error("id should start with 1"));
    }
    {
        if let Some(playlist) = playlists.data.read().await.get(target.name.as_str()) {
            if let Some(m3u_playlist) = playlist.m3u.as_ref() {
                if let Some(item) = m3u_playlist.query(&stream_id) {
                    return Ok(item.clone());
                }
                // fall through to disk lookup on cache miss
            }
        }

        let cfg: &AppConfig = app_config;
        let target_path = get_target_storage_path(&cfg.config.load(), target.name.as_str())
            .ok_or_else(|| string_to_io_error(format!("Could not find path for target {}", target.name)))?;
        let m3u_path = m3u_get_file_path_for_db(&target_path);
        let file_lock = cfg.file_locks.read_lock(&m3u_path).await;
        let m3u_path_clone = m3u_path.clone();

        task::spawn_blocking(move || -> Result<M3uPlaylistItem, Error> {
            let _guard = file_lock;
            let mut query = BPlusTreeQuery::<u32, M3uPlaylistItem>::try_new(&m3u_path_clone)?;
            match query.query_zero_copy(&stream_id) {
                Ok(Some(item)) => Ok(item),
                Ok(None) => Err(string_to_io_error(format!("Item not found: {stream_id}"))),
                Err(err) => Err(string_to_io_error(format!("Query failed for {stream_id}: {err}"))),
            }
        })
        .await
        .map_err(|err| string_to_io_error(format!("Query task failed for {stream_id}: {err}")))?
    }
}

/// Replaces the stored properties of one item, on disk and in the memory cache.
/// The rest of the item is read again under the lock, so an update that ran meanwhile stays.
pub async fn m3u_update_item_properties(
    app_config: &AppConfig,
    playlists: &PlaylistStorageState,
    target: &ConfigTarget,
    virtual_id: u32,
    properties: StreamProperties,
) -> Result<(), TuliproxError> {
    let target_path = get_target_storage_path(&app_config.config.load(), target.name.as_str())
        .ok_or_else(|| TuliproxError::RepositoryM3u(format!("Could not find path for target {}", target.name)))?;
    let m3u_path = m3u_get_file_path_for_db(&target_path);
    let file_lock = app_config.file_locks.write_lock(&m3u_path).await;
    let database = m3u_path.clone();
    // The lock goes with the writer, which runs on when this request is given up, and comes back for the cache update:
    // a publication cannot land in between.
    let written = task::spawn_blocking(move || -> Result<Option<_>, Error> {
        let mut tree = BPlusTreeUpdate::<u32, M3uPlaylistItem>::try_new_with_backoff(&database)?;
        let Some(mut item) = tree.query(&virtual_id).map_err(Error::other)? else { return Ok(None) };
        item.additional_properties = Some(properties);
        let index_path = get_file_path_for_db_index(&database);
        let snapshot = IndexSnapshot::<u32, u32>::read(&index_path).ok().flatten();
        let encoded = BPlusTreeUpdate::<u32, M3uPlaylistItem>::prepare_upsert_batch(&[(&virtual_id, &item)])?;
        tree.upsert_batch_encoded(encoded)?;
        if let Some(snapshot) = snapshot {
            snapshot.write_merged(&index_path, &[])?;
        }
        Ok(Some((item, file_lock)))
    })
    .await
    .map_err(|err| TuliproxError::RepositoryM3u(format!("Failed to join M3U database writer: {err}")))?
    .map_err(|err| cant_write_result!(RepositoryM3u, "m3u", &m3u_path, err))?;
    if let Some((item, _file_lock)) = written.filter(|_| target.use_memory_cache) {
        playlists.update_m3u_item(target, item).await;
    }
    Ok(())
}

/// Keep items belonging to `cluster`; keep everything when `None`.
///
/// Returned as an opaque closure so `iter_raw_playlist` monomorphizes over it
/// rather than taking a boxed predicate.
fn m3u_cluster_filter(cluster: Option<XtreamCluster>) -> impl Fn(&M3uPlaylistItem) -> bool + Send + 'static {
    move |item| cluster.is_none_or(|wanted| item.item_type.is_cluster(wanted))
}

pub async fn iter_raw_m3u_target_playlist(
    config: &AppConfig,
    target: &ConfigTarget,
    cluster: Option<XtreamCluster>,
) -> Option<LockedReceiverStream<Result<M3uPlaylistItem, TuliproxError>>> {
    let target_path = get_target_storage_path(&config.config.load(), target.name.as_str())?;
    let m3u_path = m3u_get_file_path_for_db(&target_path);

    iter_raw_playlist::<M3u, u32, _>(config, &m3u_path, m3u_cluster_filter(cluster)).await
}

pub async fn iter_raw_m3u_input_playlist(
    app_config: &AppConfig,
    input: &ConfigInput,
    cluster: Option<XtreamCluster>,
) -> Option<LockedReceiverStream<Result<M3uPlaylistItem, TuliproxError>>> {
    let cfg = app_config.config.load();
    let storage_path = get_input_storage_path(&input.name, &cfg.storage_dir).await.ok()?;
    let m3u_path = get_input_m3u_playlist_file_path(&storage_path, &input.name);

    iter_raw_playlist::<M3u, Arc<str>, _>(app_config, &m3u_path, m3u_cluster_filter(cluster)).await
}

pub async fn persist_input_m3u_playlist(
    app_config: &Arc<AppConfig>,
    m3u_path: &Path,
    playlist: &[PlaylistGroup],
) -> Result<(), TuliproxError> {
    let file_lock = app_config.file_locks.write_lock(m3u_path).await;
    let m3u_path_clone = m3u_path.to_path_buf();
    let stream_url_index_path = get_m3u_stream_url_index_file_path(m3u_path);

    let (tx, rx) = item_stream_channel();
    let consumer = task::spawn_blocking(move || -> Result<(), TuliproxError> {
        let _guard = file_lock;
        run_input_m3u_consumer(&m3u_path_clone, &stream_url_index_path, rx)
    });
    let items = playlist.iter().flat_map(|pg| &pg.channels).map(M3uPlaylistItem::from);
    match run_item_stream(tx, item_batches(items), Box::pin(consumer)).await {
        Ok(result) => result,
        Err(err) => {
            Err(TuliproxError::RepositoryM3u(format!("failed to write m3u playlist: {} - {err}", m3u_path.display())))
        }
    }
}

fn run_input_m3u_consumer(
    m3u_path: &Path,
    stream_url_index_path: &Path,
    mut rx: ItemStreamReceiver<M3uPlaylistItem>,
) -> Result<(), TuliproxError> {
    let mut stored = open_preserved_m3u_query(m3u_path);
    let mut writer = BPlusTreeBulkWriter::<Arc<str>, M3uPlaylistItem>::try_new(m3u_path)
        .map_err(|err| cant_write_result!(RepositoryM3u, "m3u", &m3u_path, err))?;
    let mut indexed_urls: HashMap<Arc<str>, Option<Arc<str>>> = HashMap::new();
    let mut merge_failed = false;
    loop {
        match rx.blocking_recv() {
            Some(Some(batch)) => {
                for mut item in batch {
                    if !merge_failed {
                        merge_failed = !merge_preserved_m3u_item(stored.as_mut(), &mut item, m3u_path);
                    }
                    writer
                        .push(Arc::clone(&item.provider_id), &item)
                        .map_err(|err| cant_write_result!(RepositoryM3u, "m3u", &m3u_path, err))?;
                    index_m3u_url(&mut indexed_urls, &item.url);
                    if let Some(StreamProperties::Series(series)) = &item.additional_properties {
                        if let Some(episodes) = series.details.as_ref().and_then(|details| details.episodes.as_ref()) {
                            for episode in episodes {
                                index_m3u_url(&mut indexed_urls, &episode.direct_source);
                            }
                        }
                    }
                }
            }
            Some(None) => break,
            None => {
                return Err(TuliproxError::RepositoryM3u(format!(
                    "failed to write m3u playlist: {} - stream closed before completion",
                    m3u_path.display()
                )));
            }
        }
    }
    // The open query holds a shared lock on the database the finish republishes.
    drop(stored);
    writer.finish(BPlusTreeMetadata::Empty).map_err(|err| cant_write_result!(RepositoryM3u, "m3u", &m3u_path, err))?;
    let mut stream_urls: Vec<(Arc<str>, Arc<str>)> =
        indexed_urls.into_iter().filter_map(|(identity, url)| url.map(|url| (identity, url))).collect();
    stream_urls.sort_unstable();
    BPlusTree::store_sorted(stream_url_index_path, BPlusTreeMetadata::Empty, stream_urls)
        .map_err(|err| cant_write_result!(RepositoryM3u, "m3u stream URL index", &stream_url_index_path, err))?;
    Ok(())
}

fn index_m3u_url(indexed_urls: &mut HashMap<Arc<str>, Option<Arc<str>>>, url: &Arc<str>) {
    for key in [m3u_stream_url_identity(url), m3u_flussonic_live_file_index_key(url)].into_iter().flatten() {
        if let Some(indexed_url) = indexed_urls.get_mut(key.as_str()) {
            if indexed_url.as_ref().is_some_and(|indexed| indexed.as_ref() != url.as_ref()) {
                *indexed_url = None;
            }
        } else {
            indexed_urls.insert(key.into(), Some(Arc::clone(url)));
        }
    }
}

fn open_preserved_m3u_query(m3u_path: &Path) -> Option<BPlusTreeQuery<Arc<str>, M3uPlaylistItem>> {
    if !m3u_path.exists() {
        return None;
    }
    match BPlusTreeQuery::<Arc<str>, M3uPlaylistItem>::try_new(m3u_path) {
        Ok(stored) => Some(stored),
        Err(err) => {
            warn!(
                "Failed to preserve learned Live metadata during M3U playlist rewrite for {}: failed to open existing input playlist: {err}",
                m3u_path.display()
            );
            None
        }
    }
}

pub fn get_m3u_stream_url_index_file_path(m3u_path: &Path) -> PathBuf {
    let mut path = m3u_path.to_path_buf();
    path.set_extension("stream_urls.db");
    path
}

pub async fn load_input_m3u_stream_url(
    app_config: &Arc<AppConfig>,
    input_name: &Arc<str>,
    requested_stream_url: &str,
) -> Result<Option<Arc<str>>, TuliproxError> {
    let Some(identity) = m3u_stream_url_identity(requested_stream_url) else { return Ok(None) };
    load_first_input_m3u_stream_url_by_keys(app_config, input_name, vec![identity]).await
}

/// Resolves the first index key present in the input's M3U stream URL index.
///
/// All keys are queried against one opened index, so callers probing several sibling
/// URLs pay a single lock and blocking task.
pub async fn load_first_input_m3u_stream_url_by_keys(
    app_config: &Arc<AppConfig>,
    input_name: &Arc<str>,
    keys: Vec<String>,
) -> Result<Option<Arc<str>>, TuliproxError> {
    let identities: Vec<Arc<str>> = keys.into_iter().map(Arc::from).collect();
    if identities.is_empty() {
        return Ok(None);
    }
    let cfg = app_config.config.load();
    let storage_path = build_input_storage_path(input_name, &cfg.storage_dir);
    let m3u_path = get_input_m3u_playlist_file_path(&storage_path, input_name);
    let index_path = get_m3u_stream_url_index_file_path(&m3u_path);
    if !file_exists_async(&index_path).await {
        return Ok(None);
    }

    // The playlist writer publishes the playlist and its URL index while holding the
    // playlist-path lock, so readers use the same lock as their generation boundary.
    let file_lock = app_config.file_locks.read_lock(&m3u_path).await;
    task::spawn_blocking(move || {
        let _guard = file_lock;
        let mut query = BPlusTreeQuery::<Arc<str>, Arc<str>>::try_new(&index_path).map_err(|err| {
            TuliproxError::RepositoryM3u(format!("failed to open M3U stream URL index {}: {err}", index_path.display()))
        })?;
        for identity in &identities {
            let resolved = query.query(identity).map_err(|err| {
                TuliproxError::RepositoryM3u(format!(
                    "failed to read M3U stream URL index {}: {err}",
                    index_path.display()
                ))
            })?;
            if resolved.is_some() {
                return Ok(resolved);
            }
        }
        Ok(None)
    })
    .await
    .map_err(|err| TuliproxError::RepositoryM3u(format!("failed to join M3U stream URL lookup task: {err}")))?
}

/// Merges preserved live metadata into one item. Returns false after
/// a read failure (already warned); later items stay unmerged.
fn merge_preserved_m3u_item(
    stored: Option<&mut BPlusTreeQuery<Arc<str>, M3uPlaylistItem>>,
    item: &mut M3uPlaylistItem,
    m3u_path: &Path,
) -> bool {
    let Some(stored) = stored else {
        return true;
    };
    if item.provider_id.is_empty() {
        return true;
    }
    let previous = match stored.query(&item.provider_id) {
        Ok(previous) => previous,
        Err(err) => {
            warn!(
                "Failed to preserve learned Live metadata during M3U playlist rewrite for {}: failed to read existing input playlist item: {err}",
                m3u_path.display()
            );
            return false;
        }
    };
    let Some(StreamProperties::Live(previous)) = previous.and_then(|item| item.additional_properties) else {
        return true;
    };
    match item.additional_properties.as_mut() {
        Some(StreamProperties::Live(current)) => {
            current.merge_learned_metadata_from(&previous);
        }
        None if item.item_type.is_live() => {
            let mut current = LiveStreamProperties::default();
            if current.merge_learned_metadata_from(&previous) {
                item.additional_properties = Some(StreamProperties::Live(Box::new(current)));
            }
        }
        Some(StreamProperties::Video(_) | StreamProperties::Series(_) | StreamProperties::Episode(_)) | None => {}
    }
    true
}

pub async fn load_input_m3u_playlist(
    app_config: &Arc<AppConfig>,
    m3u_path: &Path,
) -> Result<Vec<PlaylistGroup>, TuliproxError> {
    if !file_exists_async(m3u_path).await {
        return Ok(Vec::new());
    }

    let file_lock = app_config.file_locks.read_lock(m3u_path).await;
    let m3u_path = m3u_path.to_path_buf();
    let m3u_path_err = m3u_path.clone();

    let groups = task::spawn_blocking(move || -> Result<Vec<PlaylistGroup>, TuliproxError> {
        let _guard = file_lock;
        let mut groups: IndexMap<CategoryKey, PlaylistGroup> = IndexMap::new();
        let mut query = BPlusTreeQuery::<Arc<str>, M3uPlaylistItem>::try_new(&m3u_path)
            .map_err(|error| TuliproxError::RepositoryM3u(error.to_string()))?;
        let mut group_cnt = 0;
        for entry in query.iter() {
            let (_, item) = entry.map_err(|error| TuliproxError::RepositoryM3u(error.to_string()))?;
            let cluster = item.item_type.cluster();
            let key = (cluster, item.group.clone());
            groups
                .entry(key)
                .or_insert_with(|| {
                    group_cnt += 1;
                    PlaylistGroup {
                        id: group_cnt,
                        title: item.group.clone(),
                        channels: Vec::new(),
                        xtream_cluster: cluster,
                    }
                })
                .channels
                .push(PlaylistItem::from(&item));
        }
        Ok(groups.into_values().collect())
    })
    .await
    .map_err(|err| cant_read_result!(RepositoryM3u, "m3u", &m3u_path_err, err))??;

    Ok(groups)
}

#[cfg(test)]
mod tests {
    use super::{load_input_m3u_stream_url, persist_input_m3u_playlist, replace_m3u_url_line};
    use crate::{
        get_input_m3u_playlist_file_path, get_input_storage_path,
        test_config::{app_config, app_config_in},
        BPlusTreeQuery,
    };
    use shared::{
        model::{
            LiveStreamProperties, PlaylistGroup, PlaylistItem, PlaylistItemHeader, PlaylistItemType,
            SeriesStreamDetailEpisodeProperties, SeriesStreamDetailProperties, SeriesStreamProperties,
            StreamProperties, XtreamCluster,
        },
        utils::Internable,
    };
    use std::sync::Arc;

    fn live_playlist(properties: Option<LiveStreamProperties>) -> Vec<PlaylistGroup> {
        vec![PlaylistGroup {
            id: 1,
            title: "Live".intern(),
            channels: vec![PlaylistItem {
                header: PlaylistItemHeader {
                    id: "provider-1".intern(),
                    input_stream_id: "provider-1".intern(),
                    name: "Channel".intern(),
                    group: "Live".intern(),
                    item_type: PlaylistItemType::Live,
                    xtream_cluster: XtreamCluster::Live,
                    additional_properties: properties.map(|properties| StreamProperties::Live(Box::new(properties))),
                    ..PlaylistItemHeader::default()
                },
            }],
            xtream_cluster: XtreamCluster::Live,
        }]
    }

    #[test]
    fn replace_m3u_url_line_trims_trailing_whitespace() {
        let mut line =
            "#EXTINF:-1 tvg-id=\"1\" tvg-name=\"Test\" group-title=\"G\",Title\nhttp://old\n\n  \t".to_string();
        replace_m3u_url_line(&mut line, "http://new");
        assert_eq!(line, "#EXTINF:-1 tvg-id=\"1\" tvg-name=\"Test\" group-title=\"G\",Title\nhttp://new");
    }

    #[test]
    fn replace_m3u_url_line_handles_crlf() {
        let mut line = "#EXTINF:-1,Title\r\nhttp://old\r\n".to_string();
        replace_m3u_url_line(&mut line, "http://new");
        assert_eq!(line, "#EXTINF:-1,Title\r\nhttp://new");
    }

    #[test]
    fn replace_m3u_url_line_handles_no_metadata() {
        let mut line = "http://old".to_string();
        replace_m3u_url_line(&mut line, "http://new");
        assert_eq!(line, "http://old\nhttp://new");
    }

    #[tokio::test]
    async fn persist_input_m3u_playlist_preserves_learned_live_metadata_across_full_rewrite() {
        let temp = tempfile::tempdir().expect("temp dir should be created");
        let path = temp.path().join("input.db");
        let app_config = app_config();
        let learned = LiveStreamProperties {
            video: Some("learned-video".intern()),
            audio: Some("learned-audio".intern()),
            last_probed_timestamp: Some(100),
            last_success_timestamp: Some(90),
            bitrate: 2_500_000,
            ..LiveStreamProperties::default()
        };

        persist_input_m3u_playlist(&app_config, &path, &live_playlist(Some(learned)))
            .await
            .expect("initial playlist should persist");
        persist_input_m3u_playlist(&app_config, &path, &live_playlist(None))
            .await
            .expect("rewritten playlist should persist");

        let mut query = BPlusTreeQuery::<Arc<str>, shared::model::M3uPlaylistItem>::try_new(&path)
            .expect("rewritten playlist should open");
        let item = query
            .query(&"provider-1".intern())
            .expect("rewritten playlist should be readable")
            .expect("live item should remain present");
        let Some(StreamProperties::Live(properties)) = item.additional_properties else {
            panic!("expected live properties");
        };

        assert_eq!(properties.video.as_deref(), Some("learned-video"));
        assert_eq!(properties.audio.as_deref(), Some("learned-audio"));
        assert_eq!(properties.last_probed_timestamp, Some(100));
        assert_eq!(properties.last_success_timestamp, Some(90));
        assert_eq!(properties.bitrate, 2_500_000);
    }

    #[tokio::test]
    async fn persisted_stream_url_index_resolves_series_episode_alias_token() {
        let temp = tempfile::tempdir().expect("temp dir should be created");
        let app_config = app_config_in(temp.path());

        let alias_name = "backup-account".intern();
        let storage_path = get_input_storage_path(&alias_name, &app_config.config.load().storage_dir)
            .await
            .expect("alias storage should be created");
        let playlist_path = get_input_m3u_playlist_file_path(&storage_path, &alias_name);
        let playlist = vec![PlaylistGroup {
            id: 1,
            title: "Series".intern(),
            channels: vec![PlaylistItem {
                header: PlaylistItemHeader {
                    id: "series-1".intern(),
                    url: "".intern(),
                    item_type: PlaylistItemType::SeriesInfo,
                    xtream_cluster: XtreamCluster::Series,
                    additional_properties: Some(StreamProperties::Series(Box::new(SeriesStreamProperties {
                        details: Some(SeriesStreamDetailProperties::new(
                            None,
                            Vec::new(),
                            Some(vec![SeriesStreamDetailEpisodeProperties {
                                direct_source: "http://stream.example/vod/episode.mkv?token=backup-stream-token"
                                    .intern(),
                                ..SeriesStreamDetailEpisodeProperties::default()
                            }]),
                        )),
                        ..SeriesStreamProperties::default()
                    }))),
                    ..PlaylistItemHeader::default()
                },
            }],
            xtream_cluster: XtreamCluster::Series,
        }];
        persist_input_m3u_playlist(&app_config, &playlist_path, &playlist)
            .await
            .expect("alias playlist should persist");

        let resolved = load_input_m3u_stream_url(
            &app_config,
            &alias_name,
            "http://stream.example/vod/episode.mkv?token=primary-stream-token",
        )
        .await
        .expect("alias episode URL lookup should succeed");

        assert_eq!(resolved.as_deref(), Some("http://stream.example/vod/episode.mkv?token=backup-stream-token"));
    }

    #[tokio::test]
    async fn persisted_stream_url_index_resolves_account_specific_alias_token() {
        let temp = tempfile::tempdir().expect("temp dir should be created");
        let app_config = app_config_in(temp.path());

        let alias_name = "backup-account".intern();
        let storage_path = get_input_storage_path(&alias_name, &app_config.config.load().storage_dir)
            .await
            .expect("alias storage should be created");
        let playlist_path = get_input_m3u_playlist_file_path(&storage_path, &alias_name);
        let playlist = vec![PlaylistGroup {
            id: 1,
            title: "Live".intern(),
            channels: vec![PlaylistItem {
                header: PlaylistItemHeader {
                    id: "channel-323".intern(),
                    input_stream_id: "channel-323".intern(),
                    url: "http://stream.example:4000/323/mono.m3u8?token=backup-stream-token".intern(),
                    item_type: PlaylistItemType::Live,
                    xtream_cluster: XtreamCluster::Live,
                    ..PlaylistItemHeader::default()
                },
            }],
            xtream_cluster: XtreamCluster::Live,
        }];
        persist_input_m3u_playlist(&app_config, &playlist_path, &playlist)
            .await
            .expect("alias playlist should persist");

        let resolved = load_input_m3u_stream_url(
            &app_config,
            &alias_name,
            "http://stream.example:4000/323/mono.m3u8?token=primary-stream-token",
        )
        .await
        .expect("alias URL lookup should succeed");

        assert_eq!(resolved.as_deref(), Some("http://stream.example:4000/323/mono.m3u8?token=backup-stream-token"));
    }

    #[test]
    fn store_m3u_tree_keeps_last_item_for_duplicate_virtual_id() {
        let temp = tempfile::tempdir().expect("temp dir should be created");
        let db_path = temp.path().join("m3u.db");
        let make_item = |virtual_id: u32, name: &str, ordinal: u32| {
            let mut item = shared::model::M3uPlaylistItem::from(&PlaylistItem {
                header: PlaylistItemHeader {
                    id: name.intern(),
                    name: name.intern(),
                    group: "Live".intern(),
                    item_type: PlaylistItemType::Live,
                    xtream_cluster: XtreamCluster::Live,
                    source_ordinal: ordinal,
                    ..PlaylistItemHeader::default()
                },
            });
            item.virtual_id = shared::model::VirtualId::new(virtual_id);
            item
        };

        let (committed, stored) = super::store_m3u_tree(
            &db_path,
            vec![
                make_item(20, "first-20", 3),
                make_item(10, "only-10", 1),
                make_item(20, "middle-20", 2),
                make_item(20, "last-20", 0),
            ],
        );
        assert!(committed, "the tree rename landed");
        stored.expect("store_m3u_tree should succeed");

        let mut query =
            BPlusTreeQuery::<u32, shared::model::M3uPlaylistItem>::try_new(&db_path).expect("stored db should open");
        let by_key: Vec<(u32, String)> = query
            .iter()
            .map(|entry| {
                let (key, item) = entry.expect("entry should decode");
                (key, item.name.to_string())
            })
            .collect();
        assert_eq!(by_key, vec![(10, "only-10".to_string()), (20, "last-20".to_string())]);

        let index_path = crate::get_file_path_for_db_index(&db_path);
        let sorted_query = BPlusTreeQuery::<u32, shared::model::M3uPlaylistItem>::try_new(&db_path)
            .expect("stored db should open for sorted index");
        let by_ordinal: Vec<(u32, String)> = crate::bplustree::SortedIndexIterator::<
            u32,
            shared::model::M3uPlaylistItem,
            u32,
        >::open(sorted_query, &index_path)
        .expect("sorted index should open")
        .map(|entry| {
            let (key, item) = entry.expect("sorted entry should decode");
            (key, item.name.to_string())
        })
        .collect();
        assert_eq!(by_ordinal, vec![(20, "last-20".to_string()), (10, "only-10".to_string())]);
    }

    #[tokio::test]
    async fn update_item_properties_holds_file_lock_until_cache_update() {
        use crate::{
            playlist_mem_cache::{PlaylistStorageState, TargetPlaylistStorage},
            test_config::target_with_output,
        };
        use tuliprox_core::model::{M3uTargetOutput, TargetOutput};

        let temp = tempfile::tempdir().expect("temp dir should be created");
        let app_config = app_config_in(temp.path());
        let mut target = target_with_output("main", TargetOutput::M3u(M3uTargetOutput::default()));
        target.use_memory_cache = true;
        let target_path = crate::get_target_storage_path(&app_config.config.load(), "main").expect("target path");
        let db_path = super::m3u_get_file_path_for_db(&target_path);
        let mut item = shared::model::M3uPlaylistItem::from(&PlaylistItem {
            header: PlaylistItemHeader {
                id: "provider-7".intern(),
                name: "Channel".intern(),
                group: "Live".intern(),
                item_type: PlaylistItemType::Live,
                xtream_cluster: XtreamCluster::Live,
                additional_properties: Some(StreamProperties::Live(Box::new(LiveStreamProperties {
                    video: Some("old-video".intern()),
                    ..LiveStreamProperties::default()
                }))),
                ..PlaylistItemHeader::default()
            },
        });
        item.virtual_id = shared::model::VirtualId::new(7);
        if let Some(parent) = db_path.parent() {
            std::fs::create_dir_all(parent).expect("storage dir should be created");
        }
        let (committed, stored) = super::store_m3u_tree(&db_path, vec![item.clone()]);
        assert!(committed, "the tree rename landed");
        stored.expect("store should succeed");

        let playlists = Arc::new(PlaylistStorageState::new());
        let mut cache_tree = crate::BPlusTree::new();
        cache_tree.insert(7, item);
        playlists.data.write().await.insert(
            "main".to_string(),
            TargetPlaylistStorage { xtream: None, m3u: Some(cache_tree), id_mapping: None },
        );
        let cache_guard = playlists.data.write().await;

        let properties = StreamProperties::Live(Box::new(LiveStreamProperties {
            video: Some("new-video".intern()),
            ..LiveStreamProperties::default()
        }));
        let task = {
            let app_config = Arc::clone(&app_config);
            let playlists = Arc::clone(&playlists);
            tokio::spawn(async move {
                super::m3u_update_item_properties(&app_config, &playlists, &target, 7, properties).await
            })
        };

        // Wait until the disk write landed; the cache update still waits on the guard above.
        let mut landed = false;
        for _ in 0..500 {
            let on_disk = BPlusTreeQuery::<u32, shared::model::M3uPlaylistItem>::try_new(&db_path)
                .ok()
                .and_then(|mut query| query.query(&7).ok().flatten())
                .and_then(|disk_item| disk_item.additional_properties)
                .is_some_and(
                    |props| matches!(props, StreamProperties::Live(live) if live.video.as_deref() == Some("new-video")),
                );
            if on_disk {
                landed = true;
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        assert!(landed, "disk write must land while the cache update waits");

        let mut held = true;
        for _ in 0..200 {
            if task.is_finished() || app_config.file_locks.try_write_lock(&db_path).await.is_ok() {
                held = false;
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        assert!(held, "file lock must stay held while the cache update waits");
        assert!(!task.is_finished(), "cache update must wait for the cache lock");

        drop(cache_guard);
        task.await.expect("update task should finish").expect("update should succeed");

        let data = playlists.data.read().await;
        let cached = data["main"].m3u.as_ref().expect("cached m3u tree").query(&7).expect("cached item");
        let Some(StreamProperties::Live(cached_props)) = cached.additional_properties.as_ref() else {
            panic!("expected live properties in cache");
        };
        assert_eq!(cached_props.video.as_deref(), Some("new-video"));
        assert!(app_config.file_locks.try_write_lock(&db_path).await.is_ok(), "file lock is free after the update");
    }
}
