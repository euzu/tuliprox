use super::publication::playlist_has_items;
#[cfg(unix)]
use crate::xtream_repository::target_publish::check_target_replacement_filesystems;
use crate::{
    ensure_xtream_storage_path,
    epg_group_index::{epg_group_channels_path, epg_groups_path},
    epg_repository::{has_guide_rows, stage_replacement_epg},
    get_file_path_for_db_index, get_target_id_mapping_file,
    lineup_guide_index::stage_lineup_guide_index,
    lineup_guide_index_view, m3u_get_epg_file_path_for_target, m3u_get_file_path_for_db, m3u_lineup_guide_index_path,
    m3u_repository::stage_m3u_playlist,
    storage::lock_target_exports,
    strm_repository::stage_strm_playlist,
    target_id_mapping::get_uuid_index_path,
    xtream_category_view_lock_path, xtream_get_epg_file_path_for_target, xtream_lineup_guide_index_path,
    xtream_repository::target_publish::{
        prepare_target_file_replacements, publish_prepared_target_file_replacements, stage_complete_xtream_playlist,
        sync_staged_target_files, TargetEmptyReplacementMode, TargetFileReplacement,
    },
    BPlusTree, FailoverGroupStagedPublication, LineupGuideView, PlaylistM3uStorage, PlaylistStorageState,
    PlaylistXtreamStorage, TargetIdMapping, TargetPlaylistStorage,
};
use shared::{
    error::TuliproxError,
    model::{PlaylistGroup, TargetType},
};
use std::{
    collections::BTreeMap,
    io,
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex, MutexGuard,
    },
};
use tokio::{
    sync::Notify,
    time::{timeout_at, Instant},
};
use tuliprox_core::{
    model::{AppConfig, ConfigTarget, Epg, M3uTargetOutput, TargetOutput},
    utils::FileWriteGuard,
};
use uuid::Uuid;

#[derive(Debug, Default)]
struct PublicationState {
    closed: bool,
    active: usize,
    ordinary_jobs: usize,
    published: Vec<String>,
    target_failures: BTreeMap<String, String>,
    failed_publications: Vec<(String, String)>,
}

/// Coordinates the processing deadline with target publications that have begun writing.
#[derive(Debug)]
pub struct TargetReplacementDeadline {
    at: Instant,
    publication: Mutex<PublicationState>,
    drained: Notify,
    closed: Notify,
}

impl TargetReplacementDeadline {
    pub fn new(at: Instant) -> Self {
        Self { at, publication: Mutex::default(), drained: Notify::new(), closed: Notify::new() }
    }

    fn state(&self) -> MutexGuard<'_, PublicationState> {
        self.publication.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    pub fn record_target_failure(&self, target: &str, reason: &str) {
        self.state().target_failures.entry(target.to_owned()).or_insert_with(|| reason.to_owned());
    }

    /// Take failure details for terminal reporting, including commit failures that outlived processing.
    pub fn take_target_failures(&self) -> BTreeMap<String, String> {
        let mut state = self.state();
        let mut failures = std::mem::take(&mut state.target_failures);
        for (target, reason) in std::mem::take(&mut state.failed_publications) {
            failures.entry(target).or_insert(reason);
        }
        failures
    }

    fn try_begin(&self) -> io::Result<ActivePublication<'_>> {
        let mut state = self.state();
        self.check_open(&state)?;
        state.active += 1;
        Ok(ActivePublication { deadline: self, result: None })
    }

    fn check_open(&self, state: &PublicationState) -> io::Result<()> {
        if state.closed || Instant::now() >= self.at {
            Err(Self::expired())
        } else {
            Ok(())
        }
    }

    fn expired() -> io::Error {
        io::Error::new(io::ErrorKind::TimedOut, "playlist update deadline expired before publication")
    }

    async fn wait_until_closed(&self) {
        let closed = self.closed.notified();
        if !self.state().closed {
            closed.await;
        }
    }

    async fn close_and_drain(&self) -> Vec<String> {
        self.state().closed = true;
        self.closed.notify_waiters();
        loop {
            {
                let mut state = self.state();
                if state.active == 0 && state.ordinary_jobs == 0 {
                    return std::mem::take(&mut state.published);
                }
            }
            // notify_one retains a permit if the last commit finishes before we wait.
            self.drained.notified().await;
        }
    }

    /// Cancel ordinary work still preparing when processing ends, and drain work already writing.
    pub(super) async fn publish_ordinary<F, Job>(self: &Arc<Self>, operation: Job) -> io::Result<F::Output>
    where
        Job: FnOnce(Arc<OrdinaryPublication>) -> F + Send + 'static,
        F: std::future::Future + Send + 'static,
        F::Output: Send + 'static,
    {
        let publication = {
            let mut state = self.state();
            self.check_open(&state)?;
            state.ordinary_jobs += 1;
            Arc::new(OrdinaryPublication { deadline: Arc::clone(self), started: AtomicBool::new(false) })
        };
        tokio::spawn(async move {
            let future = operation(Arc::clone(&publication));
            tokio::pin!(future);
            tokio::select! {
                result = &mut future => Ok(result),
                () = publication.deadline.wait_until_closed() => {
                    if publication.started.load(Ordering::Acquire) {
                        Ok(future.await)
                    } else {
                        Err(Self::expired())
                    }
                }
            }
        })
        .await
        .map_err(io::Error::other)?
    }

    /// Wait for started publications before reporting the end of processing.
    /// At the deadline, cancel pending processing and return successfully replaced targets.
    pub async fn run<F: std::future::Future>(&self, operation: F) -> Result<F::Output, Vec<String>> {
        self.run_until(operation, std::future::pending()).await.map_err(|interrupted| interrupted.published)
    }

    /// Like [`Self::run`], but `stop` ends processing early the same way the deadline does:
    /// work still preparing is abandoned and publications already writing are drained.
    pub async fn run_until<F, S>(&self, operation: F, stop: S) -> Result<F::Output, Interrupted>
    where
        F: std::future::Future,
        S: std::future::Future<Output = ()>,
    {
        let result = tokio::select! {
            result = timeout_at(self.at, operation) => result.map_err(|_| false),
            () = stop => Err(true),
        };
        let published = self.close_and_drain().await;
        result.map_err(|stopped| Interrupted { published, stopped })
    }
}

/// Why processing ended before its operation did, and which targets were published by then.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Interrupted {
    pub published: Vec<String>,
    /// `true` when `stop` fired; `false` when the deadline passed.
    pub stopped: bool,
}

pub(crate) struct OrdinaryPublication {
    deadline: Arc<TargetReplacementDeadline>,
    started: AtomicBool,
}

impl OrdinaryPublication {
    /// Called with the writer's locks held immediately before its first live write.
    pub(crate) fn begin(publication: Option<&Self>) -> Result<(), TuliproxError> {
        if let Some(publication) = publication {
            if !publication.started.load(Ordering::Acquire) {
                let state = publication.deadline.state();
                publication
                    .deadline
                    .check_open(&state)
                    .map_err(|error| TuliproxError::RepositoryPlaylist(error.to_string()))?;
                publication.started.store(true, Ordering::Release);
            }
        }
        Ok(())
    }
}

impl Drop for OrdinaryPublication {
    fn drop(&mut self) {
        let mut state = self.deadline.state();
        state.ordinary_jobs -= 1;
        if state.closed && state.active == 0 && state.ordinary_jobs == 0 {
            self.deadline.drained.notify_one();
        }
    }
}

struct ActivePublication<'a> {
    deadline: &'a TargetReplacementDeadline,
    result: Option<(String, Result<(), String>)>,
}

impl Drop for ActivePublication<'_> {
    fn drop(&mut self) {
        let mut state = self.deadline.state();
        match self.result.take() {
            Some((target, Ok(()))) => state.published.push(target),
            Some((target, Err(reason))) => state.failed_publications.push((target, reason)),
            None => {}
        }
        state.active -= 1;
        if state.closed && state.active == 0 && state.ordinary_jobs == 0 {
            self.deadline.drained.notify_one();
        }
    }
}

pub(super) struct TargetReplacement {
    files: Vec<TargetFileReplacement>,
    staged_mapping: PathBuf,
    token: uuid::fmt::Simple,
    export_ownership_lock: Option<FileWriteGuard>,
    /// Target storage path of the staged music catalog, set when
    /// `stage_music_tracks` staged one. Its failed-publication mark
    /// clears only inside the commit that publishes the catalog.
    music_catalog_target: Option<PathBuf>,
}

/// The processing layer renders a plugin output here before the repository publishes it.
pub struct StagedPluginOutput {
    file: TargetFileReplacement,
    _scratch: TargetFileReplacement,
}

impl StagedPluginOutput {
    pub fn new(published: &Path) -> Self {
        let token = Uuid::new_v4().simple();
        let file = TargetFileReplacement::staged_file(published, token);
        let path = file.staging_path();
        let scratch = tuliprox_core::utils::tmp_path_for(path);
        let scratch = TargetFileReplacement::new(path, Some(&scratch), token);
        Self { file, _scratch: scratch }
    }

    pub fn path(&self) -> &Path { self.file.staging_path() }
}

pub type StagePluginOutputs<'a> = dyn Fn(&[PlaylistGroup], &Path) -> futures::future::BoxFuture<'static, Result<Vec<StagedPluginOutput>, TuliproxError>>
    + Sync
    + 'a;

#[derive(Default)]
pub(super) struct StagedTargetViews {
    xtream: Option<PlaylistXtreamStorage>,
    m3u: Option<PlaylistM3uStorage>,
    lock_paths: Vec<PathBuf>,
    category_view: Option<PathBuf>,
}

impl TargetReplacement {
    fn error(target: &str, error: impl std::fmt::Display) -> TuliproxError {
        TuliproxError::RepositoryPlaylist(format!("Target '{target}' replacement failed: {error}"))
    }

    pub(super) async fn stage_mapping(
        app: &AppConfig,
        target_path: &Path,
        target: &ConfigTarget,
    ) -> Result<(TargetIdMapping, FileWriteGuard, Self), TuliproxError> {
        let mapping_path = get_target_id_mapping_file(target_path);
        let lock = app.file_locks.write_lock(&mapping_path).await;
        let target_name = target.name.clone();
        let cache = target.use_memory_cache;
        tokio::task::spawn_blocking(move || {
            let token = Uuid::new_v4().simple();
            let staged_mapping = mapping_path.with_file_name(format!(".id-mapping-replace-{token}.db"));
            let index = get_uuid_index_path(&mapping_path);
            let staged_index = get_uuid_index_path(&staged_mapping);
            let files = vec![
                TargetFileReplacement::database(&mapping_path, &staged_mapping, token),
                TargetFileReplacement::database(&index, &staged_index, token),
            ]
            .into_iter()
            .collect::<io::Result<Vec<_>>>()
            .map_err(|error| Self::error(&target_name, error))?;
            let replacement =
                Self { files, staged_mapping, token, export_ownership_lock: None, music_catalog_target: None };
            for (published, staging) in [(&mapping_path, &replacement.staged_mapping), (&index, &staged_index)] {
                match std::fs::copy(published, staging) {
                    Ok(_) => {}
                    Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                    Err(error) => return Err(Self::error(&target_name, error)),
                }
            }
            // A staged mapping can allocate IDs freely. The published mapping stays untouched
            // until the same transaction that installs the prepared streams commits.
            let mut mapping = TargetIdMapping::new(&replacement.staged_mapping, cache)?;
            mapping.require_explicit_persist();
            Ok((mapping, lock, replacement))
        })
        .await
        .map_err(|error| Self::error(&target.name, error))?
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) async fn stage_outputs(
        &mut self,
        app: &Arc<AppConfig>,
        target_path: &Path,
        target: &ConfigTarget,
        base: &mut [PlaylistGroup],
        mut xtream: Option<&mut [PlaylistGroup]>,
        prepared: &mut [Option<Vec<PlaylistGroup>>],
        epg: Option<&Epg>,
        stage_plugins: Option<&StagePluginOutputs<'_>>,
    ) -> Result<StagedTargetViews, TuliproxError> {
        let mut staged = StagedTargetViews::default();
        let lineup = lineup_guide_index_view(target);
        let config = app.config.load_full();
        // One guard covers both export formats through publication. Later targets can then
        // recognize aliases to files created by an earlier target on the same volume.
        if target.output.iter().any(|output| match output {
            TargetOutput::M3u(output) => output.filename.is_some(),
            TargetOutput::Strm(_) => true,
            _ => false,
        }) {
            self.export_ownership_lock = Some(lock_target_exports(app).await);
        }
        for (output, filtered) in target.output.iter().zip(prepared) {
            let source = match output {
                TargetOutput::Xtream(_) => xtream.as_deref_mut().unwrap_or(base),
                _ => &mut *base,
            };
            let playlist = filtered.as_deref_mut().unwrap_or(source);
            let view = match output {
                TargetOutput::Xtream(_) => {
                    let storage = ensure_xtream_storage_path(&config, &target.name).await?;
                    staged.category_view = Some(xtream_category_view_lock_path(&storage));
                    staged.xtream = stage_complete_xtream_playlist(
                        &storage,
                        playlist,
                        target.use_memory_cache,
                        &mut self.files,
                        &mut staged.lock_paths,
                    )
                    .await?;
                    let epg_path = xtream_get_epg_file_path_for_target(&storage);
                    self.stage_epg(target, output, &epg_path, playlist, epg).await?;
                    staged.lock_paths.push(epg_path);
                    LineupGuideView::Xtream
                }
                TargetOutput::M3u(m3u_output) => {
                    let (m3u, files) =
                        stage_m3u_playlist(app, target, m3u_output, target_path, playlist, self.token).await?;
                    staged.m3u = m3u;
                    self.files.extend(files);
                    staged.lock_paths.push(m3u_get_file_path_for_db(target_path));
                    let epg_path = m3u_get_epg_file_path_for_target(target_path);
                    self.stage_epg(target, output, &epg_path, playlist, epg).await?;
                    staged.lock_paths.push(epg_path);
                    LineupGuideView::M3u
                }
                TargetOutput::Strm(output) => {
                    let (index, files) =
                        stage_strm_playlist(app, target, output, target_path, playlist, self.token).await?;
                    staged.lock_paths.push(index);
                    self.files.extend(files);
                    continue;
                }
                TargetOutput::Subsonic(_) => {
                    // No playlist file; without an xtream or m3u output the
                    // music radio list reads the stations from this database.
                    if target.has_output(TargetType::M3u) || target.has_output(TargetType::Xtream) {
                        continue;
                    }
                    let (m3u, files) =
                        stage_m3u_playlist(app, target, &M3uTargetOutput::default(), target_path, playlist, self.token)
                            .await?;
                    staged.m3u = m3u;
                    self.files.extend(files);
                    staged.lock_paths.push(m3u_get_file_path_for_db(target_path));
                    continue;
                }
                TargetOutput::HdHomeRun(_) | TargetOutput::Plugin(_) | TargetOutput::Stremio(_) => continue,
            };
            if lineup == Some(view) {
                let path = match view {
                    LineupGuideView::M3u => m3u_lineup_guide_index_path(target_path),
                    LineupGuideView::Xtream => xtream_lineup_guide_index_path(&config, &target.name)
                        .ok_or_else(|| Self::error(&target.name, "Xtream lineup path unavailable"))?,
                };
                self.files.push(stage_lineup_guide_index(playlist, view, &path, self.token).await?);
                staged.lock_paths.push(path);
            }
        }
        for (view, path) in [
            (LineupGuideView::M3u, Some(m3u_lineup_guide_index_path(target_path))),
            (LineupGuideView::Xtream, xtream_lineup_guide_index_path(&config, &target.name)),
        ] {
            if let Some(path) = path.filter(|path| lineup != Some(view) && path.exists()) {
                self.files.push(TargetFileReplacement::new(&path, None, self.token));
                staged.lock_paths.push(path);
            }
        }
        if target.plugin_outputs().next().is_some() {
            let stage = stage_plugins.ok_or_else(|| Self::error(&target.name, "plugin output renderer unavailable"))?;
            self.files.extend(stage(base, target_path).await?.into_iter().map(|output| output.file));
        }
        // The lineup marker commits with the replacement files, so a
        // rollback publishes neither and an empty committed lineup
        // still records the publication.
        let has_lineup_db = target.has_output(TargetType::Xtream)
            || target.has_output(TargetType::M3u)
            || (target.has_output(TargetType::Subsonic)
                && !target.has_output(TargetType::M3u)
                && !target.has_output(TargetType::Xtream));
        if has_lineup_db {
            self.stage_lineup_marker(target_path)?;
        }
        Ok(staged)
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) async fn publish(
        mut self,
        app: &AppConfig,
        target: &ConfigTarget,
        outputs: StagedTargetViews,
        state: Option<&Arc<PlaylistStorageState>>,
        mut mapping: TargetIdMapping,
        publication_locks: (Arc<FileWriteGuard>, FileWriteGuard),
        groups: FailoverGroupStagedPublication,
        mode: TargetEmptyReplacementMode,
        deadline: Option<Arc<TargetReplacementDeadline>>,
    ) -> Result<(), TuliproxError> {
        let error = |error: &dyn std::fmt::Display| Self::error(&target.name, error);
        let StagedTargetViews { xtream, m3u, mut lock_paths, category_view } = outputs;
        let cache = if target.use_memory_cache {
            Some(Arc::clone(
                &state.ok_or_else(|| Self::error(&target.name, "configured memory cache is unavailable"))?.data,
            ))
        } else {
            None
        };
        self.files.extend(
            groups.files().map(|(published, staging)| TargetFileReplacement::new(&published, staging, self.token)),
        );

        let mapping_file = self.staged_mapping.clone();
        let keep_mapping = cache.is_some();
        let mapping_name = target.name.clone();
        // Complete staging I/O before acquiring the locks shared with readers.
        let (replacement, id_mapping, groups) = tokio::task::spawn_blocking(move || {
            let mapping_error = |error| Self::error(&mapping_name, error);
            #[cfg(unix)]
            check_target_replacement_filesystems(&self.files).map_err(mapping_error)?;
            mapping.persist().map_err(mapping_error)?;
            drop(mapping);
            let id_mapping =
                if keep_mapping { Some(BPlusTree::load(&mapping_file).map_err(mapping_error)?) } else { None };
            sync_staged_target_files(&self.files).map_err(mapping_error)?;
            Ok::<_, TuliproxError>((self, id_mapping, groups))
        })
        .await
        .map_err(|err| error(&err))??;
        // Match the reader's snapshot-before-catalog lock order.
        let category_view =
            if let Some(path) = category_view { Some(app.file_locks.write_lock(&path).await) } else { None };
        // Acquire every reader lock before touching any published path.
        lock_paths.sort_unstable();
        lock_paths.dedup();
        let mut locks = Vec::with_capacity(lock_paths.len());
        for path in lock_paths {
            locks.push(app.file_locks.write_lock(&path).await);
        }
        // Back up live files before taking the cache lock shared by every target.
        let replacement = tokio::task::spawn_blocking(move || {
            let mut replacement = replacement;
            prepare_target_file_replacements(&mut replacement.files)?;
            Ok::<_, io::Error>(replacement)
        })
        .await
        .map_err(|err| error(&err))?
        .map_err(|err| error(&err))?;
        let new_cache = if let Some(data) = cache {
            Some((data.write_owned().await, TargetPlaylistStorage { xtream, m3u, id_mapping }))
        } else {
            None
        };
        let target_name = target.name.clone();
        let state = state.cloned();
        let Self { mut files, export_ownership_lock, music_catalog_target, .. } = replacement;
        // The same task owns every guard until both disk publication and cache swap are complete.
        tokio::task::spawn_blocking(move || {
            let mut publication = deadline.as_deref().map(TargetReplacementDeadline::try_begin).transpose()?;
            let result = (|| {
                let _guards = (publication_locks, category_view, locks, groups, export_ownership_lock);
                let cache = new_cache;
                publish_prepared_target_file_replacements(&mut files, &mode)?;
                // The staged catalog committed with the outputs, so an
                // earlier failed ordinary publication no longer poisons
                // this target. The clear runs inside the commit, while
                // the publication guards are still held; a rollback
                // returns before this point and clears nothing.
                if let Some(music_target) = &music_catalog_target {
                    crate::clear_target_music_catalog_failure(music_target);
                }
                if let Some((mut cache, storage)) = cache {
                    cache.insert(target_name.clone(), storage);
                }
                if let Some(state) = state {
                    state.bump_failover_group_generation(&target_name);
                }
                Ok::<_, io::Error>(())
            })();
            // Remove the remaining staging artifacts (sidecar lock, WAL) before the publication guard
            // reports completion; a drained deadline must find no staging files left behind.
            drop(files);
            if let Some(publication) = publication.as_mut() {
                publication.result = Some((target_name, result.as_ref().copied().map_err(ToString::to_string)));
            }
            result
        })
        .await
        .map_err(|err| error(&err))?
        .map_err(|err| error(&err))
    }
    /// Stages the radio lineup marker as an empty replaced file, so
    /// it publishes only when the lineup commits.
    pub(super) fn stage_lineup_marker(&mut self, target_path: &Path) -> Result<(), TuliproxError> {
        use std::io::Write;

        let published = crate::radio_lineup_marker_path(target_path);
        let staged = TargetFileReplacement::staged_file(&published, self.token);
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o644);
        }
        options.open(staged.staging_path()).and_then(|mut file| file.write_all(&[])).map_err(|err| {
            TuliproxError::RepositoryStorage(format!(
                "Failed to stage radio lineup marker {}: {err}",
                published.display()
            ))
        })?;
        self.files.push(staged);
        Ok(())
    }

    /// Stages the music catalog as one of the replaced files, so it
    /// publishes in the same transaction as the outputs. A staging
    /// failure leaves the published catalog untouched.
    pub(super) fn stage_music_tracks(&mut self, target_path: &Path, track_ids: &[String]) -> Result<(), TuliproxError> {
        use std::io::Write;

        let published = crate::get_target_music_tracks_file_path(target_path);
        let bytes = crate::storage::serialize_target_music_tracks(track_ids)?;
        let staged = TargetFileReplacement::staged_file(&published, self.token);
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let write_result = options.open(staged.staging_path()).and_then(|mut file| file.write_all(&bytes));
        write_result.map_err(|err| {
            TuliproxError::RepositoryStorage(format!(
                "Failed to stage target music tracks {}: {err}",
                published.display()
            ))
        })?;
        self.music_catalog_target = Some(target_path.to_path_buf());
        self.files.push(staged);
        Ok(())
    }

    async fn stage_epg(
        &mut self,
        target: &ConfigTarget,
        output: &TargetOutput,
        epg_path: &Path,
        playlist: &[PlaylistGroup],
        epg: Option<&Epg>,
    ) -> Result<(), TuliproxError> {
        let error = |error: &dyn std::fmt::Display| Self::error(&target.name, error);
        if let Some(epg) = epg.filter(|epg| has_guide_rows(epg) && playlist_has_items(playlist)) {
            let database = epg_path.with_file_name(format!(".epg-replace-{}.db", self.token));
            let group_index = epg_path.with_file_name(format!(".epg-groups-replace-{}.db", self.token));
            let group_channels = epg_path.with_file_name(format!(".epg-channels-replace-{}.db", self.token));
            let files = [
                TargetFileReplacement::database(epg_path, &database, self.token),
                TargetFileReplacement::database(&epg_groups_path(epg_path), &group_index, self.token),
                TargetFileReplacement::database(&epg_group_channels_path(epg_path), &group_channels, self.token),
                Ok(TargetFileReplacement::new(
                    &get_file_path_for_db_index(epg_path),
                    Some(&get_file_path_for_db_index(&database)),
                    self.token,
                )),
            ];
            let files = files.into_iter().collect::<io::Result<Vec<_>>>().map_err(|err| error(&err))?;
            self.files.extend(
                stage_replacement_epg(target, output, epg, playlist, database, group_index, group_channels, files)
                    .await?,
            );
        } else {
            self.files.extend(
                [
                    epg_path.to_path_buf(),
                    epg_groups_path(epg_path),
                    epg_group_channels_path(epg_path),
                    get_file_path_for_db_index(epg_path),
                ]
                .iter()
                .map(|path| TargetFileReplacement::new(path, None, self.token)),
            );
        }
        Ok(())
    }
}
