use super::{
    lock, now_ms, web_playback_id, NowPlayingEntry, SubsonicUserState, UserStateError, WebPlayAdmission,
    WebPlaybackAttempt, MAX_NOW_PLAYING_PER_USER, MAX_NOW_PLAYING_TOTAL, MAX_WEB_PLAYBACKS_PER_USER,
    MAX_WEB_REPORTS_PER_MINUTE, WEB_REPORT_WINDOW_MS,
};
use std::sync::atomic::Ordering;

impl SubsonicUserState {
    /// Prunes the expired now playing entries, replaces the entry of
    /// the same key, origin and client, then appends the new one.
    /// This keeps the list bounded when clients use unique names
    /// forever.
    pub fn set_now_playing(&self, entry: NowPlayingEntry) -> u64 {
        let now = now_ms();
        let mut entries = lock(&self.now_playing);
        // The epoch and configured check runs under the same lock the
        // account sync clears entries with, so an update authenticated
        // before a removal cannot land on the recreated account.
        if entry.epoch != self.epoch(&entry.key) || !self.is_configured(&entry.key) {
            return 0;
        }
        entries.retain(|existing| existing.expires_at_ms > now);
        entries.retain(|existing| {
            !(existing.key == entry.key && existing.from_web == entry.from_web && existing.client == entry.client)
        });
        let report_seq = self.next_now_playing_report();
        let key = entry.key.clone();
        entries.push(NowPlayingEntry { report_seq, ..entry });
        while entries.iter().filter(|existing| existing.key == key).count() > MAX_NOW_PLAYING_PER_USER {
            let Some(index) = entries.iter().position(|existing| existing.key == key) else { break };
            entries.remove(index);
        }
        while entries.len() > MAX_NOW_PLAYING_TOTAL {
            entries.remove(0);
        }
        report_seq
    }

    /// The next now playing report sequence, past zero.
    fn next_now_playing_report(&self) -> u64 {
        loop {
            let report = self.now_playing_reports.fetch_add(1, Ordering::SeqCst).wrapping_add(1);
            if report != 0 {
                return report;
            }
        }
    }

    /// Whether the row with this report sequence is still the
    /// current row of its user, origin and client. A report that
    /// waited on a load checks this before it enqueues its
    /// forward, so a newer report of the same client and origin
    /// wins even when it enqueued first, while the other origin
    /// keeps its own row. The check runs under the same lock
    /// that accepts newer reports. Once queued, the provider
    /// worker does not check the row again before sending.
    pub fn now_playing_is_current(&self, key: &str, from_web: bool, client: &str, report_seq: u64) -> bool {
        if report_seq == 0 {
            return false;
        }
        let now = now_ms();
        lock(&self.now_playing).iter().any(|entry| {
            entry.key == key
                && entry.from_web == from_web
                && entry.client == client
                && entry.report_seq == report_seq
                && entry.expires_at_ms > now
        })
    }

    /// A clone of the current now playing entries, oldest first.
    pub fn now_playing_entries(&self) -> Vec<NowPlayingEntry> { lock(&self.now_playing).clone() }

    /// Registers or refreshes one Web UI playback attempt and
    /// answers the attempt id the submission must name. A client
    /// id within bounds stays; an unset or overlong id gets a
    /// minted one. Refreshing a live attempt of the same track
    /// keeps its start and extends its expiry (one duration plus
    /// the slack minute), so a resume after a long pause evidences
    /// again. A live id bound to another track is rejected: the
    /// caller answers without an attempt and mints a new id.
    /// Expired attempts prune, and at most
    /// `MAX_WEB_PLAYBACKS_PER_USER` stay live, oldest first out.
    /// Answers an empty id on a binding conflict.
    pub fn register_web_playback(
        &self,
        key: &str,
        track_id: &str,
        playback_id: Option<&str>,
        duration_secs: Option<u32>,
        now_ms: i64,
    ) -> String {
        self.register_or_refresh_web_playback(key, track_id, playback_id, duration_secs, now_ms).unwrap_or_default()
    }

    /// Renews the evidence of one named Web UI playback attempt
    /// without touching the now playing list. Answers false on a
    /// binding conflict with a live attempt of another track. A
    /// retained retry whose evidence expired registers fresh, so
    /// its resubmission can count unless the recorded history
    /// already holds the id.
    pub fn refresh_web_playback(
        &self,
        key: &str,
        track_id: &str,
        playback_id: &str,
        duration_secs: Option<u32>,
        now_ms: i64,
    ) -> bool {
        self.register_or_refresh_web_playback(key, track_id, Some(playback_id), duration_secs, now_ms).is_some()
    }

    /// Whether the recorded history of one key already holds this
    /// playback id for this track through the Web adapter, so a
    /// submission naming it answers recorded without counting
    /// again. Plays a REST caller recorded under the same id
    /// never answer here. The history is the bounded recent
    /// plays, newest first; Io failures of the cold load surface
    /// to the caller. The read carries the same epoch fence as
    /// every other account-state read: a request that captured
    /// an older incarnation never answers recorded for the
    /// recreated account under the same key.
    pub async fn has_recorded_web_playback(
        &self,
        key: &str,
        epoch: u64,
        track_id: &str,
        playback_id: &str,
    ) -> Result<bool, UserStateError> {
        let Some(id) = web_playback_id(Some(playback_id)) else { return Ok(false) };
        match self.read_if_epoch(key, epoch, |data| data.recorded_playback_in(track_id, &id)).await {
            Ok(Some(recorded)) => Ok(recorded),
            Err(UserStateError::Io(message)) => Err(UserStateError::Io(message)),
            _ => Ok(false),
        }
    }

    fn register_or_refresh_web_playback(
        &self,
        key: &str,
        track_id: &str,
        playback_id: Option<&str>,
        duration_secs: Option<u32>,
        now_ms: i64,
    ) -> Option<String> {
        let wanted = web_playback_id(playback_id);
        let after_ms = i64::from(duration_secs.unwrap_or(0)).saturating_add(60).saturating_mul(1000);
        let expires_at_ms = now_ms.saturating_add(after_ms);
        let mut attempts = lock(&self.web_playbacks);
        let owned = attempts.entry(key.to_string()).or_default();
        owned.retain(|attempt| attempt.expires_at_ms > now_ms);
        // A live id stays bound to the track that registered it:
        // naming it for another track replaces nothing.
        if let Some(id) = &wanted {
            if owned.iter().any(|attempt| &attempt.playback_id == id && attempt.track_id != track_id) {
                return None;
            }
        }
        // A minted id is a fresh random id, unique across
        // restarts: a per-process sequence would repeat its
        // first value after a restart and could satisfy the
        // receipt of a play recorded before it. It must still
        // not collide with a live client id, so pick under the
        // lock and skip every live attempt.
        let playback_id = match wanted {
            Some(id) => id,
            None => loop {
                let candidate = format!("web-{}", uuid::Uuid::new_v4());
                if !owned.iter().any(|attempt| attempt.playback_id == candidate) {
                    break candidate;
                }
            },
        };
        // A refresh of the same track keeps its start and its
        // recorded or claiming state, so a resume neither loses
        // the evidence window nor frees a consumed attempt. The
        // expired prune above already dropped a consumed attempt
        // whose window closed, so its refresh starts fresh.
        let (started_ms, recorded, recording, claim_token) =
            match owned.iter().find(|attempt| attempt.playback_id == playback_id && attempt.track_id == track_id) {
                Some(existing) => (existing.started_ms, existing.recorded, existing.recording, existing.claim_token),
                None => (now_ms, false, false, 0),
            };
        owned.retain(|attempt| attempt.playback_id != playback_id);
        owned.push(WebPlaybackAttempt {
            playback_id: playback_id.clone(),
            track_id: track_id.to_string(),
            started_ms,
            expires_at_ms,
            recorded,
            recording,
            claim_token,
        });
        while owned.len() > MAX_WEB_PLAYBACKS_PER_USER {
            owned.remove(0);
        }
        Some(playback_id)
    }

    /// Spends one report from the per-minute budget of a key.
    /// Answers false without spending when the budget is spent.
    /// The monotonic clock is sampled under the budget lock, so
    /// arrival order and clock order agree; the wall clock stays
    /// for play history and evidence expiry. Playback refresh
    /// reports take this budget-only admission; they take no
    /// claim, so no token can be discarded on their path.
    pub(crate) fn spend_web_report_budget(&self, key: &str) -> bool {
        let mut reports = lock(&self.web_reports);
        let now = std::time::Instant::now();
        let window = std::time::Duration::from_millis(u64::try_from(WEB_REPORT_WINDOW_MS).unwrap_or(0));
        let times = reports.entry(key.to_string()).or_default();
        while times.front().is_some_and(|at| now.duration_since(*at) >= window) {
            times.pop_front();
        }
        if times.len() >= MAX_WEB_REPORTS_PER_MINUTE {
            return false;
        }
        times.push_back(now);
        true
    }

    /// The next Web playback claim token. Zero stays unused.
    fn next_web_claim(&self) -> u64 {
        loop {
            let token = self.web_claims.fetch_add(1, Ordering::SeqCst).wrapping_add(1);
            if token != 0 {
                return token;
            }
        }
    }

    /// Releases the claim `admit_web_play_report_with_claim` took on one
    /// named attempt without recording it, so a retry can count.
    /// Only the exact claim token settles: a stale guard whose
    /// key, track and playback id a successor reclaimed releases
    /// nothing.
    pub fn release_web_playback_recording(
        &self,
        key: &str,
        track_id: &str,
        playback_id: Option<&str>,
        claim_token: u64,
    ) {
        if claim_token == 0 {
            return;
        }
        let Some(id) = playback_id.map(str::trim).filter(|id| !id.is_empty()) else { return };
        let mut attempts = lock(&self.web_playbacks);
        if let Some(attempt) = attempts.get_mut(key).and_then(|owned| {
            owned.iter_mut().find(|attempt| {
                attempt.playback_id == id && attempt.track_id == track_id && attempt.claim_token == claim_token
            })
        }) {
            attempt.recording = false;
            attempt.claim_token = 0;
        }
    }

    /// Marks one claimed named attempt recorded after its play
    /// landed. Only the exact claim token settles it. The
    /// attempt stays in the bounded map until it expires (or
    /// the cap evicts it), so every later submission naming it
    /// answers already recorded.
    pub fn confirm_web_playback_recorded(
        &self,
        key: &str,
        track_id: &str,
        playback_id: Option<&str>,
        claim_token: u64,
    ) {
        if claim_token == 0 {
            return;
        }
        let Some(id) = playback_id.map(str::trim).filter(|id| !id.is_empty()) else { return };
        let mut attempts = lock(&self.web_playbacks);
        if let Some(attempt) = attempts.get_mut(key).and_then(|owned| {
            owned.iter_mut().find(|attempt| {
                attempt.playback_id == id && attempt.track_id == track_id && attempt.claim_token == claim_token
            })
        }) {
            attempt.recording = false;
            attempt.claim_token = 0;
            attempt.recorded = true;
        }
    }

    /// Admission bound for play reports that arrive through the Web
    /// UI: a submission counts only with live evidence of the same
    /// user and track, and every admitted report spends from the
    /// per-minute budget. A named attempt binds the evidence to
    /// that play start and is consumed by its first counted play:
    /// admission claims it under the lock, a concurrent duplicate
    /// drops, and the caller confirms it once the play is stored
    /// (or releases the claim on failure). A retry after that
    /// answers already recorded, spends no budget, and counts and
    /// forwards nothing. A report without a named attempt falls
    /// back to a live now playing entry; it has no id to consume,
    /// so it counts on its evidence alone. A dropped report
    /// spends nothing.
    /// Admission with its claim token. The token is the exact
    /// claim this call took (zero for unnamed reports and every
    /// non-admitted answer), returned under the same lock step
    /// that took the claim so no later lookup can capture a
    /// successor claim. The caller moves it straight into its
    /// guard; a budget denial releases the exact token here.
    pub fn admit_web_play_report_with_claim(
        &self,
        key: &str,
        track_id: &str,
        submission: bool,
        playback_id: Option<&str>,
        now_ms: i64,
    ) -> (WebPlayAdmission, u64) {
        if submission {
            let named = playback_id.map(str::trim).filter(|id| !id.is_empty());
            if let Some(id) = named {
                enum Claim {
                    Recorded,
                    Recording,
                    Claimed(u64),
                    Missing,
                }
                let claim = {
                    let mut attempts = lock(&self.web_playbacks);
                    match attempts.get_mut(key).and_then(|owned| {
                        owned.iter_mut().find(|attempt| {
                            attempt.playback_id == id
                                && attempt.track_id == track_id
                                && attempt.started_ms <= now_ms
                                && now_ms < attempt.expires_at_ms
                        })
                    }) {
                        Some(attempt) if attempt.recorded => Claim::Recorded,
                        Some(attempt) if attempt.recording => Claim::Recording,
                        Some(attempt) => {
                            let claim_token = self.next_web_claim();
                            attempt.recording = true;
                            attempt.claim_token = claim_token;
                            Claim::Claimed(claim_token)
                        }
                        None => Claim::Missing,
                    }
                };
                match claim {
                    Claim::Recorded => return (WebPlayAdmission::AlreadyRecorded, 0),
                    Claim::Recording | Claim::Missing => return (WebPlayAdmission::Dropped, 0),
                    Claim::Claimed(claim_token) => {
                        if self.spend_web_report_budget(key) {
                            return (WebPlayAdmission::Admitted, claim_token);
                        }
                        self.release_web_playback_recording(key, track_id, Some(id), claim_token);
                        return (WebPlayAdmission::Dropped, 0);
                    }
                }
            }
            // A named attempt always returns above; what remains
            // is the unnamed report and its now playing evidence.
            let evidenced = {
                let entries = lock(&self.now_playing);
                entries.iter().any(|entry| {
                    entry.key == key
                        && entry.track_id == track_id
                        && entry.started_ms <= now_ms
                        && now_ms < entry.expires_at_ms
                })
            };
            if !evidenced {
                return (WebPlayAdmission::Dropped, 0);
            }
        }
        if self.spend_web_report_budget(key) {
            (WebPlayAdmission::Admitted, 0)
        } else {
            (WebPlayAdmission::Dropped, 0)
        }
    }
}
