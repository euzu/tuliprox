use super::{
    lock, now_ms, state_stem, store::MusicAccounts, PendingLastFmAuth, ScrobbleConnections, ScrobbleEvent,
    ScrobbleHook, SubsonicUserState, UserStateError,
};
use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::{atomic::Ordering, Arc},
};

impl SubsonicUserState {
    /// Syncs the configured accounts from the published api-proxy
    /// config of `app_config`. Without a published config the account
    /// list stays unloaded and nothing is treated as configured.
    pub fn sync_from_config(&self, app_config: &crate::model::AppConfig) {
        if let Some(proxy) = app_config.api_proxy.load().as_ref() {
            self.sync_accounts(proxy);
        }
    }

    /// Replaces the configured accounts with the accounts of `proxy`.
    /// A key that leaves the set loses its in-memory entry, pending
    /// authorizations and now playing entries, and its incarnation:
    /// later work for that key fails closed, and a later account
    /// under a new key can never see its state. A kept key under a
    /// new username keeps its state; only the displayed name moves.
    /// Accounts without a music id have no key and no music state
    /// access. Nothing is ever deleted or moved here: state files
    /// stay on disk, and only an explicit account delete removes them.
    pub fn sync_accounts(&self, proxy: &crate::model::ApiProxyConfig) {
        let mut by_key: HashMap<String, String> = HashMap::new();
        let mut by_username: HashMap<String, String> = HashMap::new();
        let mut blocked: HashMap<String, Vec<String>> = HashMap::new();
        for target_user in &proxy.user {
            for user in &target_user.credentials {
                let Some(key) = user.music_state_key() else { continue };
                by_username.insert(user.username.clone(), key.clone());
                match by_key.entry(key) {
                    std::collections::hash_map::Entry::Occupied(existing) => {
                        blocked
                            .entry(existing.key().clone())
                            .or_insert_with(|| vec![existing.get().clone()])
                            .push(user.username.clone());
                    }
                    std::collections::hash_map::Entry::Vacant(slot) => {
                        slot.insert(user.username.clone());
                    }
                }
            }
        }
        let by_handle: HashMap<String, String> =
            by_key.keys().map(|key| (tuliprox_core::model::music_state_subject_handle(key), key.clone())).collect();
        self.apply_accounts(by_key, by_username, by_handle, blocked);
    }

    fn apply_accounts(
        &self,
        by_key: HashMap<String, String>,
        by_username: HashMap<String, String>,
        by_handle: HashMap<String, String>,
        blocked: HashMap<String, Vec<String>>,
    ) {
        let (was_loaded, removed, renamed, added, blocked_changed) = {
            let accounts = lock(&self.accounts);
            let mut removed = Vec::new();
            let mut renamed = Vec::new();
            let mut added = Vec::new();
            if accounts.loaded {
                for (key, old_name) in &accounts.by_key {
                    match by_key.get(key) {
                        None => removed.push(key.clone()),
                        Some(new_name) if new_name != old_name => renamed.push((key.clone(), new_name.clone())),
                        Some(_) => {}
                    }
                }
                for key in by_key.keys() {
                    if !accounts.by_key.contains_key(key) {
                        added.push(key.clone());
                    }
                }
            }
            let blocked_changed = accounts.loaded && accounts.blocked != blocked;
            (accounts.loaded, removed, renamed, added, blocked_changed)
        };
        {
            let mut accounts = lock(&self.accounts);
            *accounts = MusicAccounts { loaded: true, by_key, by_username, by_handle, blocked };
        }
        lock(&self.retired_entries).clear();
        for key in &removed {
            lock(&self.epochs).remove(key);
            let entry = lock(&self.users).remove(key);
            if let Some(entry) = entry {
                entry.retired.store(true, Ordering::SeqCst);
                entry.flush_generation.fetch_add(1, Ordering::SeqCst);
                lock(&self.retired_entries).insert(key.clone(), Arc::clone(&entry));
            }
            lock(&self.disk_cache).remove(&self.user_path(key));
            lock(&self.lastfm_pending).retain(|_, pending| &pending.key != key);
            lock(&self.now_playing).retain(|entry| &entry.key != key);
            lock(&self.web_reports).remove(key);
            lock(&self.web_playbacks).remove(key);
        }
        for (key, name) in &renamed {
            if let Some(entry) = lock(&self.users).get(key).cloned() {
                lock(&entry.data).username.clone_from(name);
            }
        }
        if !was_loaded || !removed.is_empty() || !renamed.is_empty() || !added.is_empty() || blocked_changed {
            self.invalidate_disk_listing();
        }
    }

    /// Whether `key` belongs to one configured account that may use
    /// music state. A blocked key of colliding accounts serves none.
    pub fn is_configured(&self, key: &str) -> bool {
        let accounts = lock(&self.accounts);
        accounts.loaded && accounts.by_key.contains_key(key) && !accounts.blocked.contains_key(key)
    }

    /// The usernames behind `key` when more than one account maps
    /// to it. Their music access stays disabled until the collision
    /// is fixed.
    pub fn blocked_usernames_for_key(&self, key: &str) -> Option<Vec<String>> {
        let accounts = lock(&self.accounts);
        accounts.loaded.then(|| accounts.blocked.get(key).cloned()).flatten()
    }

    /// The current username of the account behind `key`, when one
    /// account alone maps to it.
    pub fn username_for_key(&self, key: &str) -> Option<String> {
        let accounts = lock(&self.accounts);
        if !accounts.loaded || accounts.blocked.contains_key(key) {
            return None;
        }
        accounts.by_key.get(key).cloned()
    }

    /// The effective state key of the configured account `username`.
    pub fn key_for_username(&self, username: &str) -> Option<String> {
        let accounts = lock(&self.accounts);
        accounts.loaded.then(|| accounts.by_username.get(username).cloned()).flatten()
    }

    /// The account behind one public subject handle: its state key
    /// and current username, read under one lock so the pair never
    /// disagrees. A blocked key still resolves; the checks after
    /// the lookup stay in charge of its denial.
    pub fn account_for_handle(&self, handle: &str) -> Option<(String, String)> {
        let accounts = lock(&self.accounts);
        if !accounts.loaded {
            return None;
        }
        let key = accounts.by_handle.get(handle)?;
        let username = accounts.by_key.get(key)?;
        Some((key.clone(), username.clone()))
    }

    /// Lists one users directory for the delete below. A missing
    /// directory confirms absence; any other listing error
    /// confirms nothing, so the caller keeps the database sync
    /// target pending. Returns the entries, whether the
    /// directory is absent, and whether listing it failed.
    async fn list_state_dir(dir: &Path) -> (Vec<PathBuf>, bool, bool) {
        let mut entries = match tokio::fs::read_dir(dir).await {
            Ok(entries) => entries,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return (Vec::new(), true, false),
            Err(err) => {
                log::warn!("could not list user state dir {}: {err}", dir.display());
                return (Vec::new(), false, true);
            }
        };
        let mut paths = Vec::new();
        loop {
            match entries.next_entry().await {
                Ok(Some(entry)) => paths.push(entry.path()),
                Ok(None) => break,
                Err(err) => {
                    log::warn!("could not list user state dir {}: {err}", dir.display());
                    break;
                }
            }
        }
        (paths, false, false)
    }

    /// Deletes the state file of one key plus its sidecars. This is
    /// the only file deletion in the store, and the account delete
    /// endpoint is its only caller. The entry stays reachable while
    /// this waits for its write lock, so a flush that already passed
    /// the retired check lands its write first and the unlink below
    /// still removes it; afterwards the retired flag drops every
    /// later write, so nothing recreates the file. Best effort:
    /// every failure only logs.
    pub async fn delete_state_for_key(&self, key: &str) {
        let entry = lock(&self.users).get(key).cloned().or_else(|| lock(&self.retired_entries).remove(key));
        let guard = match &entry {
            Some(entry) => Some(entry.write_lock.lock().await),
            None => None,
        };
        if let Some(entry) = &entry {
            entry.retired.store(true, Ordering::SeqCst);
            entry.flush_generation.fetch_add(1, Ordering::SeqCst);
        }
        let stem = state_stem(key);
        let main_name = format!("{stem}.db");
        let legacy_name = format!("{stem}.json");
        let index_name = tuliprox_repository::get_file_path_for_db_index(Path::new(&main_name))
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_default();
        let lock_name = tuliprox_repository::sidecar_lock_path(Path::new(&main_name))
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_default();
        let dir = self.storage_dir.join("subsonic").join("users");
        let (paths, dir_absent, dir_unlisted) = Self::list_state_dir(&dir).await;
        let mut deleted_any = false;
        let main_path = dir.join(&main_name);
        let mut main_gone = false;
        for path in paths {
            let is_main = path == main_path;
            let Some(name) = path.file_name().map(|name| name.to_string_lossy().into_owned()) else { continue };
            // The main file, its write-ahead log, index and lock
            // sidecars, quarantine files and a leftover legacy JSON
            // file belong to this key; nothing else in the directory
            // is touched.
            if name != main_name
                && !name.starts_with(&format!("{main_name}."))
                && name != legacy_name
                && !name.starts_with(&format!("{legacy_name}."))
                && name != lock_name
                && name != index_name
            {
                continue;
            }
            match tokio::fs::metadata(&path).await {
                Ok(metadata) if metadata.is_file() => match tokio::fs::remove_file(&path).await {
                    Ok(()) => {
                        deleted_any = true;
                        main_gone |= is_main;
                        lock(&self.disk_cache).remove(&path);
                    }
                    Err(err) if err.kind() != std::io::ErrorKind::NotFound => {
                        log::warn!("could not delete music state {}: {err}", path.display());
                    }
                    Err(_) => {
                        main_gone |= is_main;
                    }
                },
                Ok(metadata) if metadata.is_dir() => match tokio::fs::remove_dir(&path).await {
                    Ok(()) => {
                        deleted_any = true;
                        main_gone |= is_main;
                        lock(&self.disk_cache).remove(&path);
                    }
                    Err(err) if err.kind() != std::io::ErrorKind::NotFound => {
                        log::warn!("could not delete music state dir {}: {err}", path.display());
                    }
                    Err(_) => {
                        main_gone |= is_main;
                    }
                },
                Ok(_) => log::warn!("music state {} is not a file or directory; leaving it", path.display()),
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                    main_gone |= is_main;
                }
                Err(err) => log::warn!("could not stat music state {}: {err}", path.display()),
            }
        }
        // A database confirmed gone takes its pending chain flag
        // with it. Any other stat error leaves the flag pending:
        // the file may still be there, and a later flush of a
        // recreated account must retry the sync instead of
        // trusting the restored marker.
        let confirmed_gone = main_gone
            || dir_absent
            || (!dir_unlisted
                && matches!(
                    tokio::fs::metadata(&main_path).await,
                    Err(err) if err.kind() == std::io::ErrorKind::NotFound
                ));
        if confirmed_gone {
            self.pending_dir_syncs.forget(&main_path);
        }
        if let Some(entry) = &entry {
            self.drop_deleted_entry(key, Some(entry));
        }
        lock(&self.retired_entries).remove(key);
        drop(guard);
        if deleted_any {
            self.invalidate_disk_listing();
        }
    }

    /// Test helper: syncs the given (username, music id) accounts in
    /// memory, like a startup above a published config that holds them.
    #[cfg(test)]
    pub fn seed_accounts_for_test(&self, accounts: &[(&str, Option<&str>)]) {
        let mut by_key: HashMap<String, String> = HashMap::new();
        let mut by_username: HashMap<String, String> = HashMap::new();
        let mut blocked: HashMap<String, Vec<String>> = HashMap::new();
        for (username, music_id) in accounts {
            let Some(key) = tuliprox_core::model::music_state_key_for(*music_id) else { continue };
            by_username.insert((*username).to_string(), key.clone());
            match by_key.entry(key) {
                std::collections::hash_map::Entry::Occupied(existing) => {
                    blocked
                        .entry(existing.key().clone())
                        .or_insert_with(|| vec![existing.get().clone()])
                        .push((*username).to_string());
                }
                std::collections::hash_map::Entry::Vacant(slot) => {
                    slot.insert((*username).to_string());
                }
            }
        }
        let by_handle: HashMap<String, String> =
            by_key.keys().map(|key| (tuliprox_core::model::music_state_subject_handle(key), key.clone())).collect();
        self.apply_accounts(by_key, by_username, by_handle, blocked);
    }

    /// Registers the scrobble hook. There is at most one hook; registering
    /// again replaces it.
    pub fn set_scrobble_hook(&self, hook: Option<Arc<dyn ScrobbleHook>>) { *lock(&self.scrobble_hook) = hook; }

    /// Hands one scrobble to the registered hook, if any. The event
    /// carries the epoch captured when the play was accepted, so work
    /// queued before a delete is dropped after a recreation.
    pub fn fire_scrobble(&self, event: &ScrobbleEvent) {
        let hook = lock(&self.scrobble_hook).clone();
        if let Some(hook) = hook {
            hook.on_scrobble(event);
        }
    }

    /// The scrobble connections of one key for its captured
    /// incarnation, read synchronously from the loaded cache. The
    /// scrobble hook runs outside async code, so an unloaded,
    /// retired or recreated state answers `None` and the caller
    /// drops the event instead of queueing it.
    pub fn scrobble_connections(&self, key: &str, epoch: u64) -> Option<ScrobbleConnections> {
        let entry = lock(&self.users).get(key).cloned()?;
        if entry.retired.load(Ordering::SeqCst) || !entry.loaded.load(Ordering::SeqCst) {
            return None;
        }
        if !self.is_configured(key) || self.epoch(key) != epoch {
            return None;
        }
        let data = lock(&entry.data);
        Some(ScrobbleConnections {
            listenbrainz_connected: data.listenbrainz_token.is_some(),
            listenbrainz_connection_id: data.listenbrainz_connection_id,
            lastfm_connected: data.lastfm.is_some(),
            lastfm_connection_id: data.lastfm_connection_id,
        })
    }

    /// Loads the state of one key for its captured incarnation and
    /// answers its scrobble connections. Work captured before a
    /// restart or recreation answers `None` for an older epoch.
    pub async fn scrobble_connections_loaded(&self, key: &str, epoch: u64) -> Option<ScrobbleConnections> {
        match self
            .read_if_epoch(key, epoch, |data| ScrobbleConnections {
                listenbrainz_connected: data.listenbrainz_token.is_some(),
                listenbrainz_connection_id: data.listenbrainz_connection_id,
                lastfm_connected: data.lastfm.is_some(),
                lastfm_connection_id: data.lastfm_connection_id,
            })
            .await
        {
            Ok(connections) => connections,
            Err(err) => {
                log::warn!("music scrobble connections of {key} could not be loaded: {err}");
                None
            }
        }
    }

    /// The incarnation epoch of one state key. The first sight of a
    /// key assigns the next store-wide incarnation id; a key that
    /// leaves the configured accounts loses its id in
    /// `apply_accounts`, so a recreated account never matches an
    /// older captured epoch, not even under a different key.
    pub fn epoch(&self, key: &str) -> u64 {
        let mut epochs = lock(&self.epochs);
        if let Some(epoch) = epochs.get(key) {
            return *epoch;
        }
        let epoch = self.next_incarnation();
        epochs.insert(key.to_string(), epoch);
        epoch
    }

    fn next_incarnation(&self) -> u64 {
        loop {
            let incarnation = self.incarnations.fetch_add(1, Ordering::SeqCst).wrapping_add(1);
            if incarnation != 0 {
                return incarnation;
            }
        }
    }

    /// The next `Last.fm` authorization attempt number. One store-wide
    /// counter seeded from the wall clock serves every user, so a
    /// recreated user never reuses an attempt number.
    pub fn next_lastfm_attempt(&self) -> u64 {
        loop {
            let attempt = self.lastfm_attempts.fetch_add(1, Ordering::SeqCst).wrapping_add(1);
            if attempt != 0 {
                return attempt;
            }
        }
    }

    /// Starts a new `Last.fm` authorization attempt of one key and
    /// returns its number. Any token bound to an older attempt stops
    /// committing from here on.
    pub async fn begin_lastfm_auth(&self, key: &str) -> Result<(u64, u64), UserStateError> {
        // The epoch captured here fences the commit: a removal and
        // recreation in between answers Stale instead of binding the
        // attempt to the new incarnation.
        let epoch = self.epoch(key);
        let attempt = self
            .update_if_epoch(key, epoch, |data| {
                let attempt = self.next_lastfm_attempt();
                data.lastfm_auth_attempt = attempt;
                Ok(attempt)
            })
            .await?;
        Ok((attempt, epoch))
    }

    /// Stores one pending `Last.fm` authorization under its token,
    /// bound to the attempt that started it, and drops the entries
    /// that already expired.
    pub fn store_lastfm_pending(
        &self,
        token: String,
        key: String,
        username: String,
        expires_at_ms: i64,
        attempt: u64,
        epoch: u64,
    ) {
        let now_ms = now_ms();
        let mut pending = lock(&self.lastfm_pending);
        pending.retain(|_, entry| entry.expires_at_ms > now_ms);
        pending.insert(token, PendingLastFmAuth { key, username, expires_at_ms, attempt, epoch });
    }

    /// Removes and returns the pending authorization of `token`, if any.
    /// Removing on take keeps every token single-use, also after a
    /// failed session exchange.
    pub fn take_lastfm_pending(&self, token: &str) -> Option<PendingLastFmAuth> {
        lock(&self.lastfm_pending).remove(token)
    }
}
