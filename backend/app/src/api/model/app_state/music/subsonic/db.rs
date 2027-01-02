#[cfg(test)]
use super::records::state_records;
use super::{
    flush::PendingDirSyncs,
    records::{
        MetaRecord, StateKey, StateRecord, StoredPlaylistHeader, KIND_BOOKMARK, KIND_LASTFM, KIND_LISTENBRAINZ,
        KIND_META, KIND_PLAY, KIND_PLAYLIST, KIND_PLAYLIST_ENTRY, KIND_QUEUE_ENTRY, KIND_RATING, KIND_RECENT_PLAY,
        KIND_STAR,
    },
    BookmarkData, LastFmSessionData, PlaylistData, QueueEntryData, UserStateData,
};
use std::{
    io,
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
};
use tuliprox_repository::{BPlusTree, BPlusTreeQuery, BPlusTreeUpdate, FlushPolicy};

/// Resolves the legacy current track and raw index of records
/// older than entry ids onto the loaded entries, where both
/// sides exist.
fn resolve_legacy_queue_current(
    data: &mut UserStateData,
    legacy_current: Option<&String>,
    legacy_index: Option<usize>,
) {
    if data.play_queue.current_entry_id.is_none() {
        if let Some(index) = legacy_index {
            if let Some(entry) = data.play_queue.entries.get(index) {
                if legacy_current.is_none_or(|current| current == &entry.track_id) {
                    data.play_queue.current_entry_id = Some(entry.entry_id);
                }
            }
        }
        if data.play_queue.current_entry_id.is_none() {
            if let Some(current) = legacy_current {
                if let Some(entry) = data.play_queue.entries.iter().find(|entry| &entry.track_id == current) {
                    data.play_queue.current_entry_id = Some(entry.entry_id);
                }
            }
        }
    }
}

/// Applies the meta record scalars to the state being assembled
/// and hands back the legacy queue current fields for resolution
/// once the entries are in.
fn apply_meta_record(data: &mut UserStateData, meta: MetaRecord) -> (Option<String>, Option<usize>) {
    data.username = meta.username;
    data.version = meta.version;
    data.lastfm_auth_attempt = meta.lastfm_auth_attempt;
    data.play_queue.current_entry_id = meta.queue_current_entry_id;
    data.play_queue.position_ms = meta.queue_position_ms;
    data.play_queue.changed_ms = meta.queue_changed_ms;
    data.play_queue.changed_by = meta.queue_changed_by;
    data.play_queue.next_entry_id = meta.queue_next_entry_id;
    data.play_queue.revision = meta.queue_revision;
    data.next_playlist_order = meta.next_playlist_order;
    data.next_play_seq = meta.next_play_seq;
    data.listenbrainz_connection_id = meta.listenbrainz_connection_id;
    data.lastfm_connection_id = meta.lastfm_connection_id;
    data.play_queue.position_version = meta.queue_position_version;
    (meta.queue_current, meta.queue_current_index)
}

/// Sorts the loaded playlist headers into list order, attaches
/// their entry records, and seeds the entry baselines from them.
/// Records arrive in sorted key order, so each playlist's
/// entries already stand in position order. Entries whose header
/// is gone stay out with it.
fn attach_playlist_entries(
    data: &mut UserStateData,
    mut playlists: Vec<(u64, PlaylistData)>,
    playlist_entries: Vec<(String, usize, String)>,
) {
    playlists.sort_by_key(|(order, _)| *order);
    data.playlists = playlists.into_iter().map(|(_, playlist)| playlist).collect();
    for (playlist_id, _, track_id) in playlist_entries {
        if let Some(playlist) = data.playlists.iter_mut().find(|playlist| playlist.id == playlist_id) {
            playlist.entries.push(track_id);
        }
    }
    for playlist in &data.playlists {
        data.playlist_entry_baseline.insert(playlist.id.clone(), playlist.entries.clone());
    }
}

/// Assembles a state from its records in sorted key order,
/// streaming one record at a time so the load never holds a full
/// second copy of the file next to the state it builds. A record
/// whose value variant does not match its kind byte fails the load.
fn records_to_data(records: impl Iterator<Item = io::Result<(StateKey, StateRecord)>>) -> io::Result<UserStateData> {
    let mut data = UserStateData::default();
    let mut legacy_queue_current: Option<String> = None;
    let mut legacy_queue_index: Option<usize> = None;
    let mut playlists: Vec<(u64, PlaylistData)> = Vec::new();
    let mut playlist_entries: Vec<(String, usize, String)> = Vec::new();
    for entry in records {
        let ((kind, id), record) = entry?;
        match (kind, record) {
            (KIND_META, StateRecord::Meta(meta)) => {
                let (legacy_current, legacy_index) = apply_meta_record(&mut data, meta);
                legacy_queue_current = legacy_current;
                legacy_queue_index = legacy_index;
            }
            (KIND_STAR, StateRecord::Star(starred_ms)) => {
                data.starred.insert(id, starred_ms);
            }
            (KIND_RATING, StateRecord::Rating(rating)) => {
                data.ratings.insert(id, rating);
            }
            (KIND_PLAY, StateRecord::Play(play)) => {
                data.plays.insert(id, play);
            }
            (KIND_PLAYLIST, StateRecord::Playlist(stored)) => {
                playlists.push((
                    stored.order,
                    PlaylistData {
                        id: stored.id,
                        name: stored.name,
                        comment: stored.comment,
                        public: stored.public,
                        created_ms: stored.created_ms,
                        changed_ms: stored.changed_ms,
                        entries: Vec::new(),
                        source_url: stored.source_url,
                        order: stored.order,
                        revision: stored.revision,
                    },
                ));
            }
            (KIND_PLAYLIST_ENTRY, StateRecord::PlaylistEntry(track_id)) => {
                let separator = id.rfind('\u{0}');
                let parsed = separator.and_then(|at| {
                    let (playlist_id, position) = id.split_at(at);
                    position[1..].parse::<usize>().ok().map(|position| (playlist_id.to_string(), position))
                });
                if let Some((playlist_id, position)) = parsed {
                    playlist_entries.push((playlist_id, position, track_id));
                }
            }
            (KIND_QUEUE_ENTRY, StateRecord::QueueEntry(stored)) => {
                let order = id.parse::<u64>().unwrap_or(0);
                data.play_queue.entries.push(QueueEntryData {
                    order,
                    entry_id: stored.entry_id,
                    track_id: stored.track_id,
                });
            }
            (KIND_BOOKMARK, StateRecord::Bookmark(stored)) => {
                data.bookmarks.insert(
                    id,
                    BookmarkData {
                        position_ms: stored.position_ms,
                        comment: stored.comment,
                        created_ms: stored.created_ms,
                        changed_ms: stored.changed_ms,
                    },
                );
            }
            (KIND_LISTENBRAINZ, StateRecord::ListenBrainz(token)) => {
                data.listenbrainz_token = Some(token);
            }
            (KIND_LASTFM, StateRecord::LastFm(stored)) => {
                data.lastfm = Some(LastFmSessionData { session_key: stored.session_key, username: stored.username });
            }
            (KIND_RECENT_PLAY, StateRecord::RecentPlay(stored)) => {
                data.recent_plays.push((stored.track_id, stored.played_at_ms));
                data.recent_play_seqs.push(stored.seq);
                data.recent_playback_ids.push(stored.playback_id);
                data.recent_playback_from_web.push(stored.from_web);
            }
            (kind, _) => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("record kind {kind} carries a mismatched value"),
                ));
            }
        }
    }
    attach_playlist_entries(&mut data, playlists, playlist_entries);
    // The counters in the meta record lead their items, but a file
    // written with hand-picked orders or sequences must not hand
    // out an order or sequence that a loaded item already carries.
    if let Some(max_order) = data.playlists.iter().map(|playlist| playlist.order).max() {
        data.next_playlist_order = data.next_playlist_order.max(max_order.saturating_add(1));
    }
    if let Some(max_seq) = data.recent_play_seqs.iter().copied().max() {
        data.next_play_seq = data.next_play_seq.max(max_seq.saturating_add(1));
    }
    resolve_legacy_queue_current(&mut data, legacy_queue_current.as_ref(), legacy_queue_index);
    if let Some(max_id) = data.play_queue.entries.iter().map(|entry| entry.entry_id).max() {
        data.play_queue.next_entry_id = data.play_queue.next_entry_id.max(max_id.saturating_add(1));
    }
    Ok(data)
}

/// Whether one load failure proves the stored bytes are corrupt:
/// a decode or format error, or a truncated read. Every other
/// error (permissions, recovery failures) may clear on its own, so
/// it never quarantines a readable database.
pub(super) fn is_corruption_error(err: &io::Error) -> bool {
    matches!(err.kind(), io::ErrorKind::InvalidData | io::ErrorKind::UnexpectedEof)
}

/// Replays a pending write-ahead log of one state database, when
/// one waits. A pending WAL is checked before a missing database
/// reads as empty: recovery needs the main file, so its failure
/// keeps the caller from reading an empty state beside a WAL that
/// still holds committed work.
fn recover_pending_wal_if_any(path: &Path) -> io::Result<()> {
    let wal_pending = tuliprox_repository::wal_path(path).try_exists()?
        || tuliprox_repository::wal_temporary_path(path).try_exists()?;
    if wal_pending {
        tuliprox_repository::recover_pending_wal(path)?;
    }
    Ok(())
}

/// Reads every record of one state database. A missing file reads
/// as `None`. Opening the database replays a pending write-ahead
/// log first, so an interrupted flush still lands.
pub(super) fn load_user_db(path: &Path) -> io::Result<Option<UserStateData>> {
    // Recovery runs as its own step before the database opens, so
    // a WAL failure answers as a recovery failure and never as a
    // decode failure of the main file.
    recover_pending_wal_if_any(path)?;
    match path.try_exists() {
        Ok(false) => return Ok(None),
        Ok(true) => {}
        Err(err) => return Err(err),
    }
    let mut query = match BPlusTreeQuery::<StateKey, StateRecord>::try_new(path) {
        Ok(query) => query,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(err),
    };
    // The query drops here, at the end of the load, so its memory
    // mapped snapshot is released as soon as the state is built.
    records_to_data(query.iter()).map(Some)
}

/// Reads only the playlist header records of one state database,
/// in stored list order. A missing file reads as `None`. Entry
/// records stay unread, so a listing page never walks them.
pub(super) fn load_playlist_headers(path: &Path) -> io::Result<Option<Vec<StoredPlaylistHeader>>> {
    recover_pending_wal_if_any(path)?;
    match path.try_exists() {
        Ok(false) => return Ok(None),
        Ok(true) => {}
        Err(err) => return Err(err),
    }
    let mut query = match BPlusTreeQuery::<StateKey, StateRecord>::try_new(path) {
        Ok(query) => query,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(err),
    };
    let start: StateKey = (KIND_PLAYLIST, String::new());
    let end: StateKey = (KIND_PLAYLIST + 1, String::new());
    let mut headers = Vec::new();
    for entry in query.range_iter(std::ops::Bound::Included(&start), std::ops::Bound::Excluded(&end)) {
        let (_, record) = entry?;
        match record {
            StateRecord::Playlist(header) => headers.push(header),
            _ => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "playlist header range carries a mismatched value",
                ));
            }
        }
    }
    headers.sort_by_key(|header| header.order);
    Ok(Some(headers))
}

/// Reads one playlist with its entries from one state database: a
/// point query for the header plus a range read over that
/// playlist's entry records. A missing file or header reads as
/// `None`.
pub(super) fn load_playlist_full(path: &Path, playlist_id: &str) -> io::Result<Option<PlaylistData>> {
    recover_pending_wal_if_any(path)?;
    match path.try_exists() {
        Ok(false) => return Ok(None),
        Ok(true) => {}
        Err(err) => return Err(err),
    }
    let mut query = match BPlusTreeQuery::<StateKey, StateRecord>::try_new(path) {
        Ok(query) => query,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(err),
    };
    let header_key = (KIND_PLAYLIST, playlist_id.to_string());
    let found = query.query(&header_key).map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err.to_string()))?;
    let Some(StateRecord::Playlist(header)) = found else { return Ok(None) };
    let start: StateKey = (KIND_PLAYLIST_ENTRY, format!("{playlist_id}\u{0}"));
    let end: StateKey = (KIND_PLAYLIST_ENTRY, format!("{playlist_id}\u{1}"));
    let mut entries = Vec::new();
    for entry in query.range_iter(std::ops::Bound::Included(&start), std::ops::Bound::Excluded(&end)) {
        let (_, record) = entry?;
        match record {
            StateRecord::PlaylistEntry(track_id) => entries.push(track_id),
            _ => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "playlist entry range carries a mismatched value",
                ));
            }
        }
    }
    Ok(Some(PlaylistData {
        id: header.id,
        name: header.name,
        comment: header.comment,
        public: header.public,
        created_ms: header.created_ms,
        changed_ms: header.changed_ms,
        entries,
        source_url: header.source_url,
        order: header.order,
        revision: header.revision,
    }))
}

/// Restricts one file to the owner, like the secret-bearing files
/// elsewhere in the store. Best effort outside unix.
#[cfg(unix)]
fn chmod_owner_only(path: &Path) {
    use std::os::unix::fs::PermissionsExt;
    let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
}

#[cfg(not(unix))]
fn chmod_owner_only(_path: &Path) {}

/// Creates the users directory owner-only and tightens it when it
/// already exists with wider permissions. The databases inside hold
/// credentials, so other accounts on the host never list or open
/// them.
fn ensure_users_dir(parent: &Path) -> io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
        // Create with the owner-only mode in the same step, then
        // tighten a pre-existing directory; a failed tightening
        // fails the caller instead of leaving secrets listed.
        let mut builder = std::fs::DirBuilder::new();
        builder.recursive(true).mode(0o700);
        builder.create(parent)?;
        std::fs::set_permissions(parent, std::fs::Permissions::from_mode(0o700))?;
    }
    #[cfg(not(unix))]
    {
        std::fs::create_dir_all(parent)?;
    }
    Ok(())
}

/// Sequence for staging file names. One name per creation keeps
/// concurrent creations for different users apart; the process
/// id keeps a restarted process off a crashed predecessor's
/// staging file.
static DB_STAGING_SEQUENCE: AtomicU64 = AtomicU64::new(0);

fn db_staging_path(path: &Path) -> PathBuf {
    let sequence = DB_STAGING_SEQUENCE.fetch_add(1, Ordering::SeqCst);
    let stem = path.file_name().map_or_else(|| "state.db".to_string(), |name| name.to_string_lossy().into_owned());
    let staging_name = format!("{stem}.staging-{}-{sequence}", std::process::id());
    match path.parent() {
        Some(parent) => parent.join(staging_name),
        None => PathBuf::from(staging_name),
    }
}

/// Removes only the staging artifacts of one creation. The
/// destination is never an artifact of this set, so a failure
/// here cannot unlink a database another writer published.
fn remove_db_staging(path: &Path, staging: &Path) -> io::Result<()> {
    match tuliprox_repository::BPlusTreeStagingArtifacts::new(path, staging) {
        Ok(artifacts) => artifacts.remove_owned_staging_artifacts(),
        Err(_) => std::fs::remove_file(staging),
    }
}

/// The sync targets one creation publication always covers,
/// storage directory first and the database file itself last:
/// the storage directory, every directory below it down to
/// `users`, and the database. The sync function syncs the
/// containing directory of each target, so the pass fsyncs
/// the storage directory's entry in its parent, then the
/// storage, `subsonic` and `users` directories, with the last
/// target fsyncing `users` for the database entry itself.
/// Ancestors above the storage directory are the operator's
/// provisioned path and never sync. The chain syncs on every
/// creation, whether the hierarchy already existed or this
/// creation made it, so no discovery of created directories
/// is needed. A database outside the storage directory syncs
/// only its own containing directory.
pub(super) fn creation_sync_targets(path: &Path, storage_dir: &Path) -> Vec<PathBuf> {
    let Ok(relative) = path.strip_prefix(storage_dir) else {
        return vec![path.to_path_buf()];
    };
    let mut targets = vec![storage_dir.to_path_buf()];
    let mut current = storage_dir.to_path_buf();
    for component in relative.components() {
        current.push(component.as_os_str());
        targets.push(current.clone());
    }
    targets
}

/// Publishes the staged file at the destination without ever
/// replacing an existing one: one no-replace move claims the
/// final name, so a database that appeared meanwhile answers
/// `AlreadyExists` and stays exact, and no copy ever writes
/// partial contents at the final name. A platform without a
/// safe move fails here and creates no destination. After the
/// final name exists, the bounded containing chain syncs
/// before success, so an OS crash cannot lose an entry the
/// caller already counts as persisted. A sync failure sets
/// the pending flag of the database and surfaces as an error;
/// the published file stays in place.
pub(super) fn publish_db_staging(
    staging: &Path,
    path: &Path,
    storage_dir: &Path,
    sync_dir: &dyn Fn(&Path) -> io::Result<()>,
    pending: &PendingDirSyncs,
) -> io::Result<()> {
    tuliprox_repository::with_exclusive_sidecar_lock(path, || {
        // A WAL at the destination belongs to a database this
        // creation plan never saw; publishing beside it leaves a
        // database whose next cold load recovers that WAL.
        for wal in [tuliprox_repository::wal_path(path), tuliprox_repository::wal_temporary_path(path)] {
            if wal.try_exists()? {
                return Err(io::Error::other(format!("destination write-ahead log exists: {}", wal.display())));
            }
        }
        tuliprox_core::utils::move_file_platform(staging, path, false)?;
        pending.sync_chain(path, storage_dir, sync_dir, None)
    })
}

/// Creates the state database from the complete record set. The
/// tree is built and stored in a staging file owned by this
/// operation, then published without replacing an existing
/// destination. An existing database answers `AlreadyExists`,
/// so a creation plan never lands in a database that appeared
/// after the plan was built, and no incremental write follows
/// the publication. A destination WAL refuses publication and
/// stays in place. On failure only the staging artifacts are
/// removed; a directory sync failure after the move keeps the
/// published file, sets the pending flag of the database, and
/// surfaces through the caller's unknown-baseline path instead.
pub(super) fn create_user_db_from_records(
    path: &Path,
    storage_dir: &Path,
    upserts: &[(StateKey, StateRecord)],
    sync_dir: &dyn Fn(&Path) -> io::Result<()>,
    after_staging: &dyn Fn() -> io::Result<()>,
    pending: &PendingDirSyncs,
) -> io::Result<()> {
    if let Some(parent) = path.parent() {
        ensure_users_dir(parent)?;
    }
    let staging = db_staging_path(path);
    let staged = (|| -> io::Result<()> {
        let mut tree = BPlusTree::<StateKey, StateRecord>::new();
        for (key, value) in upserts {
            tree.insert(key.clone(), value.clone());
        }
        tree.store(&staging)?;
        after_staging()?;
        publish_db_staging(&staging, path, storage_dir, sync_dir, pending)
    })();
    match staged {
        Ok(()) => {
            // The database is published and synced; removing
            // the staging artifacts is separate cleanup and a
            // failure here only logs.
            if let Err(err) = remove_db_staging(path, &staging) {
                log::warn!("could not remove staging artifacts of {}: {err}", path.display());
            }
            chmod_owner_only(path);
            Ok(())
        }
        Err(err) => {
            let _ = remove_db_staging(path, &staging);
            Err(err)
        }
    }
}

/// Writes one complete state as a database file. Test builds
/// only, so endpoint tests can seed disk state without a store.
#[cfg(test)]
pub(crate) fn write_state_db_for_test(path: &Path, data: &UserStateData) {
    if let Some(parent) = path.parent() {
        ensure_users_dir(parent).expect("users dir");
    }
    let mut tree = BPlusTree::<StateKey, StateRecord>::new();
    for (key, value) in state_records(data) {
        tree.insert(key, value);
    }
    tree.store(path).expect("state db");
}

/// Writes one record diff as a single batch commit. With
/// `create_if_missing` the complete record set is published
/// from a staging file and an existing database fails with
/// `AlreadyExists` untouched; deletes name records of the
/// empty baseline a creation diffs against, so none exist.
/// Without it the open requires the existing database and a
/// vanished file fails with `NotFound`. Either way the caller
/// reconciles against disk instead of landing a batch in the
/// wrong tree.
pub(super) fn write_user_diff(
    path: &Path,
    storage_dir: &Path,
    upserts: &[(StateKey, StateRecord)],
    deletes: &[StateKey],
    create_if_missing: bool,
    pending: &PendingDirSyncs,
) -> io::Result<()> {
    write_user_diff_inner(
        path,
        storage_dir,
        upserts,
        deletes,
        create_if_missing,
        &tuliprox_repository::sync_parent_directory,
        &|| Ok(()),
        pending,
    )
}

/// The write above with the publication hooks explicit: the
/// directory sync runs after the final name exists, and
/// `after_staging` runs after the staging writer created its
/// artifact and before publication. Production passes the real
/// sync and a no-op hook; tests inject failures at both points.
#[allow(clippy::too_many_arguments)]
pub(super) fn write_user_diff_inner(
    path: &Path,
    storage_dir: &Path,
    upserts: &[(StateKey, StateRecord)],
    deletes: &[StateKey],
    create_if_missing: bool,
    sync_dir: &dyn Fn(&Path) -> io::Result<()>,
    after_staging: &dyn Fn() -> io::Result<()>,
    pending: &PendingDirSyncs,
) -> io::Result<()> {
    if create_if_missing {
        return create_user_db_from_records(path, storage_dir, upserts, sync_dir, after_staging, pending);
    }
    if upserts.is_empty() && deletes.is_empty() {
        return Ok(());
    }
    let mut tree = BPlusTreeUpdate::<StateKey, StateRecord>::try_new_with_backoff(path)?;
    tree.set_flush_policy(FlushPolicy::Batch);
    if !upserts.is_empty() {
        let refs: Vec<(&StateKey, &StateRecord)> = upserts.iter().map(|(key, value)| (key, value)).collect();
        tree.upsert_batch(&refs)?;
    }
    if !deletes.is_empty() {
        let refs: Vec<&StateKey> = deletes.iter().collect();
        tree.delete_batch(&refs)?;
    }
    tree.commit()?;
    chmod_owner_only(path);
    chmod_owner_only(&tuliprox_repository::wal_path(path));
    chmod_owner_only(&tuliprox_repository::wal_temporary_path(path));
    Ok(())
}
