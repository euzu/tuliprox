use super::circuit::{
    compute_cooldown, new_member_entry, record_input_failure_in_shared, CircuitAdmission, CircuitEntry, CircuitPolicy,
    CircuitSharedState, CircuitState, CircuitView, FailureClass, HalfOpenGuard, InputFailureFence, MemberKey,
};
use arc_swap::{ArcSwap, ArcSwapOption};
use dashmap::DashMap;
use shared::model::{AudioChannels, AudioCodec, MediaQuality, StreamProperties, VideoCodec, VideoResolution};
use std::{
    collections::{HashMap, HashSet},
    sync::Arc,
    time::{Duration, Instant},
};
use tuliprox_repository::GroupMember;

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum QosKey {
    Provider { input: Arc<str>, provider_id: u32 },
    TargetMember { target: Arc<str>, member_vid: u32 },
}

pub fn member_key(member: &GroupMember) -> MemberKey {
    (Arc::clone(&member.input_name), Arc::clone(&member.input_stream_id))
}

pub fn qos_key(target_name: &str, member: &GroupMember) -> QosKey {
    if member.provider_id > 0 {
        QosKey::Provider { input: Arc::clone(&member.input_name), provider_id: member.provider_id }
    } else {
        QosKey::TargetMember { target: Arc::from(target_name), member_vid: member.member_vid.get() }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct QosPart {
    pub score_24h: u8,
    pub score_7d: u8,
    pub confidence: u8,
    pub failure_streak: u32,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProbePart {
    pub resolution: VideoResolution,
    pub codec: VideoCodec,
    pub bitrate_kbps: u32,
    pub audio_codec: AudioCodec,
    pub audio_channels: AudioChannels,
    pub audio_language: Option<Arc<str>>,
    /// True when the video fields are a seed copied from stored member
    /// data or untouched defaults, false for a runtime probe result. A
    /// newer stored seed refreshes seeded video fields but never a
    /// runtime video result.
    pub stored_video: bool,
    /// Same provenance for the audio fields.
    pub stored_audio: bool,
}

/// Probe data stored on the member at assembly time; `None` when it carries no usable probe.
pub fn stored_probe_part(member: &GroupMember) -> Option<ProbePart> {
    let Some(StreamProperties::Live(live)) = &member.additional_properties else {
        return None;
    };
    let quality = MediaQuality::from_ffprobe_info(live.audio.as_deref(), live.video.as_deref()).unwrap_or_default();
    let probe = ProbePart {
        resolution: quality.resolution,
        codec: quality.video_codec,
        bitrate_kbps: live.bitrate / 1000,
        audio_codec: quality.audio_codec,
        audio_channels: quality.audio_channels,
        audio_language: None,
        stored_video: true,
        stored_audio: true,
    };
    let video_usable =
        probe.resolution != VideoResolution::Unknown || probe.codec != VideoCodec::Other || probe.bitrate_kbps > 0;
    let audio_usable = probe.audio_codec != AudioCodec::Other || probe.audio_channels != AudioChannels::Unknown;
    if !video_usable && !audio_usable {
        return None;
    }
    Some(probe)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MemberHealth {
    pub qos: Option<QosPart>,
    pub probe: Option<ProbePart>,
    pub circuit: CircuitView,
}

pub struct MemberHealthIndex {
    qos: ArcSwap<HashMap<QosKey, QosPart>>,
    /// Patched per probe result; a map clone per patch would cost O(n) for every probed stream.
    probe: DashMap<MemberKey, ProbePart>,
    /// Keys of all failover group members. Probe results of other streams are not kept;
    /// `None` until the members are known.
    member_keys: ArcSwapOption<HashSet<MemberKey>>,
    shared: Arc<CircuitSharedState>,
    policy: ArcSwap<CircuitPolicy>,
    event_sink: ArcSwap<Option<Arc<dyn shared::model::EventSink>>>,
}

impl Default for MemberHealthIndex {
    fn default() -> Self { Self::new(CircuitPolicy::default()) }
}

impl MemberHealthIndex {
    pub fn new(policy: CircuitPolicy) -> Self {
        Self {
            qos: ArcSwap::from_pointee(HashMap::new()),
            probe: DashMap::new(),
            member_keys: ArcSwapOption::empty(),
            shared: Arc::new(CircuitSharedState::default()),
            policy: ArcSwap::from_pointee(policy),
            event_sink: ArcSwap::from_pointee(None),
        }
    }

    pub fn set_event_sink(&self, sink: Arc<dyn shared::model::EventSink>) {
        self.event_sink.store(Arc::new(Some(sink)));
    }

    fn emit_circuit_changed(&self, input_name: Arc<str>, input_stream_id: Arc<str>, state: CircuitState) {
        if let Some(sink) = self.event_sink.load().as_ref() {
            sink.emit(shared::model::EventMessage::FailoverGroupCircuitChanged { input_name, input_stream_id, state });
        }
    }

    pub fn health(&self, target_name: &str, member: &GroupMember, now: Instant) -> MemberHealth {
        let q_key = qos_key(target_name, member);
        let qos = self.qos.load().get(&q_key).copied();
        let m_key = member_key(member);
        let probe = self.probe.get(&m_key).map(|entry| entry.value().clone());
        let circuit = self.circuit_view(&m_key, now);
        MemberHealth { qos, probe, circuit }
    }

    pub fn replace_qos(&self, entries: impl IntoIterator<Item = (QosKey, QosPart)>) {
        let mut map = HashMap::new();
        for (k, v) in entries {
            match map.entry(k) {
                std::collections::hash_map::Entry::Vacant(e) => {
                    e.insert(v);
                }
                std::collections::hash_map::Entry::Occupied(mut e) => {
                    if v.confidence >= e.get().confidence {
                        e.insert(v);
                    }
                }
            }
        }
        self.qos.store(Arc::new(map));
    }

    pub fn replace_qos_merge(&self, entries: impl IntoIterator<Item = (QosKey, QosPart)>) {
        let mut map = (**self.qos.load()).clone();
        for (k, v) in entries {
            match map.entry(k) {
                std::collections::hash_map::Entry::Vacant(e) => {
                    e.insert(v);
                }
                std::collections::hash_map::Entry::Occupied(mut e) => {
                    if v.confidence >= e.get().confidence {
                        e.insert(v);
                    }
                }
            }
        }
        self.qos.store(Arc::new(map));
    }

    /// Restricts probe data to `keys` and drops what is stored for other streams.
    pub fn set_member_keys(&self, keys: HashSet<MemberKey>) {
        self.probe.retain(|key, _| keys.contains(key));
        // Entries of departed members go unless a trial runs or the open period still lasts.
        // A pruned entry generation stays while its guard can still settle.
        let now = Instant::now();
        self.shared.circuits.retain(|key, entry| {
            let keep = keys.contains(key)
                || match entry.state {
                    CircuitState::Closed => false,
                    CircuitState::HalfOpenInFlight => true,
                    CircuitState::OpenUntil(until) => now < until,
                };
            if !keep {
                self.shared.note_pruned_member(key, entry.trial_gen);
            }
            keep
        });
        self.member_keys.store(Some(Arc::new(keys)));
    }

    fn tracks_probe(&self, key: &MemberKey) -> bool {
        self.member_keys.load().as_ref().is_none_or(|keys| keys.contains(key))
    }

    /// Seeds the probe entry from the stored member data. Stored seeds
    /// refresh in place per part, so a playlist update wins over seeded
    /// fields while runtime probe results stay. Unusable stored
    /// properties drop the seeded parts and keep runtime parts.
    pub fn seed_stored_probe(&self, member: &GroupMember) {
        use dashmap::mapref::entry::Entry;

        let key = member_key(member);
        if !self.tracks_probe(&key) {
            return;
        }
        match stored_probe_part(member) {
            Some(seed) => match self.probe.entry(key) {
                Entry::Vacant(entry) => {
                    entry.insert(seed);
                }
                Entry::Occupied(mut entry) => {
                    let part = entry.get_mut();
                    if part.stored_video {
                        part.resolution.clone_from(&seed.resolution);
                        part.codec.clone_from(&seed.codec);
                        part.bitrate_kbps = seed.bitrate_kbps;
                    }
                    if part.stored_audio {
                        part.audio_codec.clone_from(&seed.audio_codec);
                        part.audio_channels.clone_from(&seed.audio_channels);
                        part.audio_language.clone_from(&seed.audio_language);
                    }
                }
            },
            None => {
                if let Entry::Occupied(mut entry) = self.probe.entry(key) {
                    let part = entry.get_mut();
                    if part.stored_video && part.stored_audio {
                        entry.remove();
                        return;
                    }
                    if part.stored_video {
                        part.resolution = VideoResolution::default();
                        part.codec = VideoCodec::default();
                        part.bitrate_kbps = 0;
                    }
                    if part.stored_audio {
                        part.audio_codec = AudioCodec::default();
                        part.audio_channels = AudioChannels::default();
                        part.audio_language = None;
                    }
                }
            }
        }
    }

    pub fn patch_probe(&self, key: &MemberKey, video_json: Option<&str>, bitrate_kbps: u32) {
        if !self.tracks_probe(key) {
            return;
        }
        let quality = MediaQuality::from_ffprobe_info(None, video_json);
        let (resolution, codec) =
            quality.map_or((VideoResolution::default(), VideoCodec::default()), |q| (q.resolution, q.video_codec));

        self.probe
            .entry(key.clone())
            .and_modify(|part| {
                part.resolution.clone_from(&resolution);
                part.codec.clone_from(&codec);
                part.bitrate_kbps = bitrate_kbps;
                part.stored_video = false;
            })
            .or_insert_with(|| ProbePart {
                resolution: resolution.clone(),
                codec: codec.clone(),
                bitrate_kbps,
                audio_codec: AudioCodec::default(),
                audio_channels: AudioChannels::default(),
                audio_language: None,
                stored_video: false,
                stored_audio: true,
            });
    }

    pub fn patch_probe_audio(&self, key: &MemberKey, audio_json: Option<&str>) {
        if !self.tracks_probe(key) {
            return;
        }
        let quality = MediaQuality::from_ffprobe_info(audio_json, None);
        let (audio_codec, audio_channels) =
            quality.map_or((AudioCodec::default(), AudioChannels::default()), |q| (q.audio_codec, q.audio_channels));

        let audio_language = audio_json.and_then(|raw| {
            let val = serde_json::from_str::<serde_json::Value>(raw).ok()?;
            let obj = match &val {
                serde_json::Value::Object(map) => Some(map),
                serde_json::Value::Array(arr) => arr.first().and_then(serde_json::Value::as_object),
                _ => None,
            }?;
            let lang = obj
                .get("tags")
                .and_then(|t| t.get("language").or_else(|| t.get("LANGUAGE")))
                .or_else(|| obj.get("language"))
                .and_then(|l| l.as_str())?;
            let lower = lang.trim().to_lowercase();
            if lower.is_empty() || lower == "und" {
                None
            } else {
                Some(Arc::<str>::from(lower))
            }
        });

        self.probe
            .entry(key.clone())
            .and_modify(|part| {
                part.audio_codec.clone_from(&audio_codec);
                part.audio_channels.clone_from(&audio_channels);
                part.audio_language.clone_from(&audio_language);
                part.stored_audio = false;
            })
            .or_insert_with(|| ProbePart {
                resolution: VideoResolution::default(),
                codec: VideoCodec::default(),
                bitrate_kbps: 0,
                audio_codec: audio_codec.clone(),
                audio_channels: audio_channels.clone(),
                audio_language: audio_language.clone(),
                stored_video: true,
                stored_audio: false,
            });
    }

    pub fn admit(&self, key: &MemberKey, now: Instant) -> CircuitAdmission {
        let mut acquired_input_half_open = false;
        let mut input_gen: Option<u64> = None;

        // 1. Check input circuit first
        if let Some(mut input_entry) = self.shared.input_circuits.get_mut(&key.0) {
            match input_entry.circuit.state {
                CircuitState::Closed => {}
                CircuitState::OpenUntil(until) => {
                    if now < until {
                        return CircuitAdmission::Open;
                    }
                    input_entry.circuit.state = CircuitState::HalfOpenInFlight;
                    input_entry.circuit.trial_gen = input_entry.circuit.trial_gen.wrapping_add(1);
                    input_gen = Some(input_entry.circuit.trial_gen);
                    acquired_input_half_open = true;
                }
                CircuitState::HalfOpenInFlight => {
                    return CircuitAdmission::Open;
                }
            }
        }

        // 2. Check member circuit
        let mut revert_input = false;
        let mut emit_half_open = false;
        let trial_gen = self.shared.next_member_gen();
        let admission = match self.shared.circuits.get_mut(key) {
            None => {
                if acquired_input_half_open {
                    // A missing member entry stays missing; the guard carries the
                    // kept pruned generation, or zero when nothing is kept.
                    let member_gen = self.shared.register_guard_for_absent(key);
                    CircuitAdmission::HalfOpen(HalfOpenGuard {
                        member_key: (Arc::clone(&key.0), Arc::clone(&key.1)),
                        member_gen,
                        member_trial: false,
                        input_name: Some(Arc::clone(&key.0)),
                        input_gen,
                        admit_time: now,
                        shared: Arc::clone(&self.shared),
                        consumed: false,
                    })
                } else {
                    CircuitAdmission::Closed
                }
            }
            Some(mut member_entry) => match member_entry.state {
                CircuitState::Closed => {
                    if acquired_input_half_open {
                        self.shared.register_guard(key);
                        CircuitAdmission::HalfOpen(HalfOpenGuard {
                            member_key: (Arc::clone(&key.0), Arc::clone(&key.1)),
                            member_gen: member_entry.trial_gen,
                            member_trial: false,
                            input_name: Some(Arc::clone(&key.0)),
                            input_gen,
                            admit_time: now,
                            shared: Arc::clone(&self.shared),
                            consumed: false,
                        })
                    } else {
                        CircuitAdmission::Closed
                    }
                }
                CircuitState::OpenUntil(until) => {
                    if now < until {
                        revert_input = true;
                        CircuitAdmission::Open
                    } else {
                        member_entry.state = CircuitState::HalfOpenInFlight;
                        member_entry.trial_gen = trial_gen;
                        emit_half_open = true;
                        self.shared.register_guard(key);
                        CircuitAdmission::HalfOpen(HalfOpenGuard {
                            member_key: (Arc::clone(&key.0), Arc::clone(&key.1)),
                            member_gen: member_entry.trial_gen,
                            member_trial: true,
                            input_name: if acquired_input_half_open { Some(Arc::clone(&key.0)) } else { None },
                            input_gen,
                            admit_time: now,
                            shared: Arc::clone(&self.shared),
                            consumed: false,
                        })
                    }
                }
                CircuitState::HalfOpenInFlight => {
                    revert_input = true;
                    CircuitAdmission::Open
                }
            },
        };

        // Events go out after the entry lock is released, so a sink that reads the index cannot deadlock.
        if emit_half_open {
            self.emit_circuit_changed(Arc::clone(&key.0), Arc::clone(&key.1), CircuitState::HalfOpenInFlight);
        }
        if revert_input && acquired_input_half_open {
            if let Some(gen) = input_gen {
                self.revert_input_trial(&key.0, gen, now);
            }
        }

        admission
    }

    /// Reverts an input trial to open only while its generation is still current.
    fn revert_input_trial(&self, input: &Arc<str>, gen: u64, admit_time: Instant) {
        if let Some(mut entry) = self.shared.input_circuits.get_mut(input) {
            if entry.circuit.state == CircuitState::HalfOpenInFlight && entry.circuit.trial_gen == gen {
                entry.circuit.state = CircuitState::OpenUntil(admit_time);
            }
        }
    }

    pub fn record_failure(&self, key: &MemberKey, now: Instant) {
        self.record_classified_failure(key, FailureClass::Stream, now);
    }

    pub fn record_classified_failure(&self, key: &MemberKey, class: FailureClass, now: Instant) {
        let policy = self.policy.load();
        if class.opens_member_circuit() {
            let opened = {
                let fresh = new_member_entry(&self.shared);
                let mut entry = self.shared.circuits.entry(key.clone()).or_insert(fresh);
                count_member_failure(&mut entry, &policy, now)
            };
            if let Some(state) = opened {
                self.emit_circuit_changed(Arc::clone(&key.0), Arc::clone(&key.1), state);
            }
        }
        if class.counts_for_input() {
            record_input_failure_in_shared(&self.shared, key, now, &policy, None);
        }
    }

    pub fn record_success(&self, key: &MemberKey) {
        let was_open = {
            let Some(mut entry) = self.shared.circuits.get_mut(key) else {
                return;
            };
            // A success without a trial guard belongs to a closed admission; it must not
            // close a half-open trial owned by a guard.
            if entry.state == CircuitState::HalfOpenInFlight {
                return;
            }
            let was_open = entry.state != CircuitState::Closed;
            entry.failures = 0;
            entry.open_level = 0;
            entry.state = CircuitState::Closed;
            was_open
        };
        if was_open {
            self.emit_circuit_changed(Arc::clone(&key.0), Arc::clone(&key.1), CircuitState::Closed);
        }
    }

    /// Closes the member circuit after an admin re-enable; a paused input circuit closes with it.
    /// The `QoS` failure streak stays unchanged. Both entries get a new trial generation, so a
    /// half-open guard admitted before the reset changes nothing when it resolves afterwards.
    pub fn reset_circuit(&self, key: &MemberKey) {
        let mut was_open = {
            // The entry is created when missing with a fresh generation: a guard
            // admitted for a missing member carries generation 0 and stays stale.
            let fresh = new_member_entry(&self.shared);
            let mut entry = self.shared.circuits.entry(key.clone()).or_insert(fresh);
            let open = entry.state != CircuitState::Closed;
            entry.failures = 0;
            entry.open_level = 0;
            entry.state = CircuitState::Closed;
            entry.trial_gen = self.shared.next_member_gen();
            open
        };
        if let Some(mut input_entry) = self.shared.input_circuits.get_mut(&key.0) {
            input_entry.circuit.trial_gen = input_entry.circuit.trial_gen.wrapping_add(1);
            if input_entry.circuit.state != CircuitState::Closed {
                was_open = true;
                input_entry.circuit.failures = 0;
                input_entry.circuit.open_level = 0;
                input_entry.circuit.state = CircuitState::Closed;
                input_entry.recent.clear();
            }
        }
        if was_open {
            self.emit_circuit_changed(Arc::clone(&key.0), Arc::clone(&key.1), CircuitState::Closed);
        }
    }

    pub fn record_failure_with(&self, guard: HalfOpenGuard, now: Instant) {
        self.record_classified_failure_with(guard, FailureClass::Stream, now);
    }

    pub fn record_classified_failure_with(&self, mut guard: HalfOpenGuard, class: FailureClass, now: Instant) {
        guard.consumed = true;
        let policy = self.policy.load();
        // Whether the member leg of this guard is still current (no reset or newer trial since).
        let mut member_current = false;

        if guard.member_trial {
            if class.opens_member_circuit() {
                let opened = {
                    let mut settled = None;
                    if let Some(mut entry) = self.shared.circuits.get_mut(&guard.member_key) {
                        if entry.state == CircuitState::HalfOpenInFlight && entry.trial_gen == guard.member_gen {
                            member_current = true;
                            let cooldown = compute_cooldown(&policy, entry.open_level);
                            entry.state = CircuitState::OpenUntil(now + cooldown);
                            entry.open_level = entry.open_level.saturating_add(1);
                            settled = Some(entry.state);
                        }
                    }
                    settled
                };
                if let Some(state) = opened {
                    self.emit_circuit_changed(Arc::clone(&guard.member_key.0), Arc::clone(&guard.member_key.1), state);
                }
            } else if let Some(mut entry) = self.shared.circuits.get_mut(&guard.member_key) {
                if entry.state == CircuitState::HalfOpenInFlight && entry.trial_gen == guard.member_gen {
                    member_current = true;
                    entry.state = CircuitState::OpenUntil(guard.admit_time);
                }
            }
        } else if class.opens_member_circuit() {
            use dashmap::mapref::entry::Entry;

            let fresh = new_member_entry(&self.shared);
            let opened = match self.shared.circuits.entry(guard.member_key.clone()) {
                Entry::Occupied(mut occupied) => {
                    let entry = occupied.get_mut();
                    if entry.trial_gen == guard.member_gen && entry.state == CircuitState::Closed {
                        member_current = true;
                        count_member_failure(entry, &policy, now)
                    } else {
                        None
                    }
                }
                Entry::Vacant(vacant) if guard.member_gen == self.shared.absent_member_gen(&guard.member_key) => {
                    member_current = true;
                    count_member_failure(&mut vacant.insert(fresh), &policy, now)
                }
                Entry::Vacant(_) => None,
            };
            if let Some(state) = opened {
                self.emit_circuit_changed(Arc::clone(&guard.member_key.0), Arc::clone(&guard.member_key.1), state);
            }
        } else {
            member_current = self.shared.circuits.get(&guard.member_key).map_or_else(
                || guard.member_gen == self.shared.absent_member_gen(&guard.member_key),
                |entry| entry.trial_gen == guard.member_gen,
            );
        }

        let mut input_settled = false;
        if let (Some(input), Some(gen)) = (&guard.input_name, guard.input_gen) {
            if let Some(mut entry) = self.shared.input_circuits.get_mut(input) {
                if entry.circuit.state == CircuitState::HalfOpenInFlight && entry.circuit.trial_gen == gen {
                    if class.counts_for_input() {
                        let cooldown = compute_cooldown(&policy, entry.circuit.open_level);
                        entry.circuit.state = CircuitState::OpenUntil(now + cooldown);
                        entry.circuit.open_level = entry.circuit.open_level.saturating_add(1);
                        input_settled = true;
                    } else {
                        entry.circuit.state = CircuitState::OpenUntil(guard.admit_time);
                    }
                }
            }
        }
        // Without an input trial the failure counts for the input only while the member leg is current;
        // a guard made stale by a reset must not open the input circuit.
        if class.counts_for_input() && (input_settled || (guard.input_gen.is_none() && member_current)) {
            let input_gen = guard
                .input_gen
                .or_else(|| self.shared.input_circuits.get(&guard.member_key.0).map(|entry| entry.circuit.trial_gen));
            let fence = InputFailureFence { member_gen: guard.member_gen, input_gen };
            record_input_failure_in_shared(&self.shared, &guard.member_key, now, &policy, Some(fence));
        }
    }

    pub fn record_success_with(&self, mut guard: HalfOpenGuard) {
        guard.consumed = true;
        let member_closed = {
            let mut closed = false;
            if let Some(mut entry) = self.shared.circuits.get_mut(&guard.member_key) {
                let applies = if guard.member_trial {
                    entry.state == CircuitState::HalfOpenInFlight && entry.trial_gen == guard.member_gen
                } else {
                    entry.state == CircuitState::Closed && entry.trial_gen == guard.member_gen
                };
                if applies {
                    let was_open = entry.state != CircuitState::Closed;
                    entry.failures = 0;
                    entry.open_level = 0;
                    entry.state = CircuitState::Closed;
                    closed = was_open;
                }
            }
            closed
        };
        if member_closed {
            self.emit_circuit_changed(
                Arc::clone(&guard.member_key.0),
                Arc::clone(&guard.member_key.1),
                CircuitState::Closed,
            );
        }
        if let (Some(input), Some(gen)) = (&guard.input_name, guard.input_gen) {
            if let Some(mut entry) = self.shared.input_circuits.get_mut(input) {
                if entry.circuit.state == CircuitState::HalfOpenInFlight && entry.circuit.trial_gen == gen {
                    entry.circuit.failures = 0;
                    entry.circuit.open_level = 0;
                    entry.circuit.state = CircuitState::Closed;
                    entry.recent.clear();
                }
            }
        }
    }

    pub fn circuit_view(&self, key: &MemberKey, now: Instant) -> CircuitView {
        // The view combines both circuits: an active open state wins over half-open, and two
        // open states report the larger remaining time.
        let mut open_remaining: Option<Duration> = None;
        let mut half_open = false;
        if let Some(input_entry) = self.shared.input_circuits.get(&key.0) {
            match input_entry.circuit.state {
                CircuitState::OpenUntil(until) => {
                    if now < until {
                        open_remaining = Some(until.saturating_duration_since(now));
                    } else {
                        half_open = true;
                    }
                }
                CircuitState::HalfOpenInFlight => {
                    half_open = true;
                }
                CircuitState::Closed => {}
            }
        }

        let member_view = match self.shared.circuits.get(key) {
            None => CircuitView::Closed,
            Some(entry) => match entry.state {
                CircuitState::Closed => {
                    if entry.failures > 0 {
                        CircuitView::Counting(entry.failures)
                    } else {
                        CircuitView::Closed
                    }
                }
                CircuitState::OpenUntil(until) => {
                    if now < until {
                        let remaining = until.saturating_duration_since(now);
                        open_remaining = Some(open_remaining.map_or(remaining, |current| current.max(remaining)));
                        CircuitView::Closed
                    } else {
                        half_open = true;
                        CircuitView::Closed
                    }
                }
                CircuitState::HalfOpenInFlight => {
                    half_open = true;
                    CircuitView::Closed
                }
            },
        };

        if let Some(remaining) = open_remaining {
            return CircuitView::Open { remaining };
        }
        if half_open {
            return CircuitView::HalfOpenInFlight;
        }
        member_view
    }

    pub fn input_circuit_view(&self, input_name: &str, now: Instant) -> CircuitView {
        let Some(entry) = self.shared.input_circuits.get(input_name) else {
            return CircuitView::Closed;
        };
        match entry.circuit.state {
            CircuitState::Closed => {
                let policy = self.policy.load();
                let window = policy.input_window;
                let mut distinct = std::collections::HashSet::new();
                let mut count = 0usize;
                for (k, ts) in &entry.recent {
                    let in_window = if *ts <= now { now.duration_since(*ts) <= window } else { true };
                    if in_window {
                        count += 1;
                        distinct.insert(&k.1);
                    }
                }
                if distinct.len() >= 2 && count > 0 {
                    CircuitView::Counting(u8::try_from(count).unwrap_or(u8::MAX))
                } else {
                    CircuitView::Closed
                }
            }
            CircuitState::OpenUntil(until) => {
                if now < until {
                    CircuitView::Open { remaining: until.saturating_duration_since(now) }
                } else {
                    // The cooldown expired; the next attempt is the trial.
                    CircuitView::HalfOpenInFlight
                }
            }
            CircuitState::HalfOpenInFlight => CircuitView::HalfOpenInFlight,
        }
    }

    pub fn set_policy(&self, policy: CircuitPolicy) { self.policy.store(Arc::new(policy)); }

    pub fn policy(&self) -> Arc<CircuitPolicy> { self.policy.load_full() }
}

/// Counts one member failure and returns the new open state when the threshold opens the circuit.
fn count_member_failure(entry: &mut CircuitEntry, policy: &CircuitPolicy, now: Instant) -> Option<CircuitState> {
    entry.failures = entry.failures.saturating_add(1);
    if entry.failures >= policy.failures && entry.state == CircuitState::Closed {
        let cooldown = compute_cooldown(policy, entry.open_level);
        entry.state = CircuitState::OpenUntil(now + cooldown);
        entry.open_level = entry.open_level.saturating_add(1);
        Some(entry.state)
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use shared::model::{LiveStreamProperties, PlaylistItemType, StreamProperties, VirtualId, XtreamCluster};
    use std::{sync::Mutex, time::Duration};

    #[derive(Default)]
    struct RecordingSink {
        events: Mutex<Vec<shared::model::EventMessage>>,
    }

    impl shared::model::EventSink for RecordingSink {
        fn emit(&self, event: shared::model::EventMessage) { self.events.lock().expect("sink lock").push(event); }
    }

    struct ResetOnCircuitSink {
        index: Arc<MemberHealthIndex>,
        key: MemberKey,
        armed: std::sync::atomic::AtomicBool,
        done: std::sync::atomic::AtomicBool,
    }

    impl shared::model::EventSink for ResetOnCircuitSink {
        fn emit(&self, event: shared::model::EventMessage) {
            use std::sync::atomic::Ordering;
            if !self.armed.load(Ordering::Relaxed) || self.done.swap(true, Ordering::Relaxed) {
                return;
            }
            if let shared::model::EventMessage::FailoverGroupCircuitChanged { input_name, input_stream_id, .. } = &event
            {
                if input_name.as_ref() == self.key.0.as_ref() && input_stream_id.as_ref() == self.key.1.as_ref() {
                    self.index.reset_circuit(&self.key);
                }
            }
        }
    }

    fn qos(score_24h: u8, score_7d: u8, confidence: u8) -> QosPart {
        QosPart { score_24h, score_7d, confidence, failure_streak: 0 }
    }

    fn test_member(input: &str, stream_id: &str, provider_id: u32, member_vid: u32) -> GroupMember {
        GroupMember {
            member_vid: VirtualId::new(member_vid),
            input_name: input.into(),
            provider_id,
            input_stream_id: stream_id.into(),
            url: format!("http://{input}.invalid/{stream_id}.ts").into(),
            item_type: PlaylistItemType::Live,
            cluster: XtreamCluster::Live,
            title: "ZDF".into(),
            archive: None,
            epg_channel_id: None,
            additional_properties: None,
            input_url: Arc::from(""),
            upstream_user_agent: None,
            group: None,
        }
    }

    fn stored_member(
        input: &str,
        stream_id: &str,
        provider_id: u32,
        member_vid: u32,
        video: &str,
        bitrate: u32,
    ) -> GroupMember {
        let mut member = test_member(input, stream_id, provider_id, member_vid);
        member.additional_properties = Some(StreamProperties::Live(Box::new(LiveStreamProperties {
            video: Some(video.into()),
            bitrate,
            ..LiveStreamProperties::default()
        })));
        member
    }

    fn stored_audio_member(
        input: &str,
        stream_id: &str,
        provider_id: u32,
        member_vid: u32,
        audio: &str,
    ) -> GroupMember {
        let mut member = test_member(input, stream_id, provider_id, member_vid);
        member.additional_properties = Some(StreamProperties::Live(Box::new(LiveStreamProperties {
            audio: Some(audio.into()),
            ..Default::default()
        })));
        member
    }

    fn stored_video_audio_member(
        input: &str,
        stream_id: &str,
        provider_id: u32,
        member_vid: u32,
        video: &str,
        audio: &str,
        bitrate: u32,
    ) -> GroupMember {
        let mut member = test_member(input, stream_id, provider_id, member_vid);
        member.additional_properties = Some(StreamProperties::Live(Box::new(LiveStreamProperties {
            video: Some(video.into()),
            audio: Some(audio.into()),
            bitrate,
            ..LiveStreamProperties::default()
        })));
        member
    }

    #[test]
    fn stored_probe_part_parses_video_and_bitrate_bps() {
        let member =
            stored_member("solis", "1", 1, 101, r#"{"codec_name":"h264","width":1920,"height":1080}"#, 4_500_000);
        let probe = stored_probe_part(&member).expect("stored probe");
        assert_eq!(probe.resolution, VideoResolution::P1080);
        assert_eq!(probe.codec, VideoCodec::H264);
        assert_eq!(probe.bitrate_kbps, 4_500);
    }

    #[test]
    fn stored_probe_part_keeps_bitrate_without_ffprobe_info() {
        let mut member = test_member("solis", "1", 1, 101);
        member.additional_properties = Some(StreamProperties::Live(Box::new(LiveStreamProperties {
            bitrate: 4_500_000,
            ..LiveStreamProperties::default()
        })));
        let probe = stored_probe_part(&member).expect("bitrate-only stored probe");
        assert_eq!(probe.bitrate_kbps, 4_500);
        assert_eq!(probe.resolution, VideoResolution::Unknown);
        assert_eq!(probe.codec, VideoCodec::Other);
    }

    #[test]
    fn stored_probe_part_is_none_without_usable_stored_data() {
        assert_eq!(stored_probe_part(&test_member("solis", "1", 1, 101)), None);
        let unknown = stored_member("solis", "1", 1, 101, r#"{"codec_name":"xyz"}"#, 0);
        assert_eq!(stored_probe_part(&unknown), None);
        let unknown_audio = stored_audio_member("solis", "1", 1, 101, r#"{"codec_name":"xyz"}"#);
        assert_eq!(stored_probe_part(&unknown_audio), None, "unknown audio alone carries no usable probe");
    }

    #[test]
    fn stored_probe_part_keeps_usable_audio_without_usable_video() {
        let member = stored_audio_member("solis", "1", 1, 101, r#"{"codec_name":"aac","channels":2}"#);
        let probe = stored_probe_part(&member).expect("audio-only stored probe");
        assert_eq!(probe.audio_codec, AudioCodec::AAC);
        assert_eq!(probe.audio_channels, AudioChannels::Stereo);
        assert_eq!(probe.resolution, VideoResolution::Unknown);
        assert_eq!(probe.codec, VideoCodec::Other);
        assert_eq!(probe.bitrate_kbps, 0);
    }

    #[test]
    fn seed_stored_probe_keeps_stored_audio_when_refreshed_video_is_unusable() {
        let index = MemberHealthIndex::new(CircuitPolicy::default());
        let target: Arc<str> = "Main".into();
        let seeded = stored_video_audio_member(
            "solis",
            "1",
            1,
            101,
            r#"{"codec_name":"h264","width":1920,"height":1080}"#,
            r#"{"codec_name":"aac","channels":2}"#,
            4_500_000,
        );
        index.seed_stored_probe(&seeded);
        let refreshed = stored_audio_member("solis", "1", 1, 101, r#"{"codec_name":"aac","channels":2}"#);
        index.seed_stored_probe(&refreshed);
        let probe = index.health(&target, &refreshed, Instant::now()).probe.expect("probe keeps the stored audio");
        assert_eq!(probe.audio_codec, AudioCodec::AAC);
        assert_eq!(probe.audio_channels, AudioChannels::Stereo);
        assert_eq!(probe.resolution, VideoResolution::Unknown, "unusable refreshed video replaces the seeded video");
        assert_eq!(probe.bitrate_kbps, 0);
    }

    #[test]
    fn seed_stored_probe_keeps_stored_audio_next_to_a_runtime_video() {
        let index = MemberHealthIndex::new(CircuitPolicy::default());
        let target: Arc<str> = "Main".into();
        let runtime = test_member("solis", "1", 1, 101);
        index.patch_probe(&member_key(&runtime), Some(r#"{"codec_name":"hevc","width":1280,"height":720}"#), 3_000);
        let refreshed = stored_audio_member("solis", "1", 1, 101, r#"{"codec_name":"aac","channels":2}"#);
        index.seed_stored_probe(&refreshed);
        let probe = index.health(&target, &refreshed, Instant::now()).probe.expect("runtime probe");
        assert_eq!(probe.resolution, VideoResolution::P720, "the runtime video stays");
        assert_eq!(probe.codec, VideoCodec::H265);
        assert_eq!(probe.audio_codec, AudioCodec::AAC, "the stored audio lands next to the runtime video");
        assert_eq!(probe.audio_channels, AudioChannels::Stereo);
    }

    #[test]
    fn seed_stored_probe_fills_absent_entry_and_keeps_runtime_entry() {
        let index = MemberHealthIndex::new(CircuitPolicy::default());
        let target: Arc<str> = "Main".into();
        let seeded =
            stored_member("solis", "1", 1, 101, r#"{"codec_name":"h264","width":1920,"height":1080}"#, 4_500_000);
        index.seed_stored_probe(&seeded);
        let probe = index.health(&target, &seeded, Instant::now()).probe.expect("seeded probe");
        assert_eq!(
            (probe.resolution, probe.codec, probe.bitrate_kbps),
            (VideoResolution::P1080, VideoCodec::H264, 4_500)
        );

        let runtime =
            stored_member("solis", "2", 1, 102, r#"{"codec_name":"h264","width":1920,"height":1080}"#, 4_500_000);
        index.patch_probe(&member_key(&runtime), Some(r#"{"codec_name":"hevc","width":1280,"height":720}"#), 3_000);
        index.seed_stored_probe(&runtime);
        let probe = index.health(&target, &runtime, Instant::now()).probe.expect("runtime probe");
        assert_eq!(
            (probe.resolution, probe.codec, probe.bitrate_kbps),
            (VideoResolution::P720, VideoCodec::H265, 3_000)
        );
    }

    #[test]
    fn seed_stored_probe_refreshes_stored_seed_but_keeps_runtime_probe() {
        let index = MemberHealthIndex::new(CircuitPolicy::default());
        let target: Arc<str> = "Main".into();
        let old = stored_member("solis", "1", 1, 101, r#"{"codec_name":"h264","width":1920,"height":1080}"#, 4_500_000);
        index.seed_stored_probe(&old);
        let refreshed =
            stored_member("solis", "1", 1, 101, r#"{"codec_name":"hevc","width":1280,"height":720}"#, 3_000_000);
        index.seed_stored_probe(&refreshed);
        let probe = index.health(&target, &refreshed, Instant::now()).probe.expect("seeded probe");
        assert_eq!(probe.resolution, VideoResolution::P720, "a refreshed stored seed replaces the old seed");

        index.patch_probe(&member_key(&refreshed), Some(r#"{"codec_name":"h264","width":1920,"height":1080}"#), 4_500);
        index.seed_stored_probe(&old);
        let probe = index.health(&target, &refreshed, Instant::now()).probe.expect("runtime probe");
        assert_eq!(
            (probe.resolution, probe.codec, probe.bitrate_kbps),
            (VideoResolution::P1080, VideoCodec::H264, 4_500),
            "a runtime probe survives a later stored seed"
        );
    }

    #[test]
    fn seed_stored_probe_removes_seed_when_refreshed_properties_are_unusable() {
        let index = MemberHealthIndex::new(CircuitPolicy::default());
        let target: Arc<str> = "Main".into();
        let seeded =
            stored_member("solis", "1", 1, 101, r#"{"codec_name":"h264","width":1920,"height":1080}"#, 4_500_000);
        index.seed_stored_probe(&seeded);
        assert_eq!(
            index.health(&target, &seeded, Instant::now()).probe.expect("seeded probe").resolution,
            VideoResolution::P1080
        );

        let unusable = test_member("solis", "1", 1, 101);
        index.seed_stored_probe(&unusable);
        assert!(
            index.health(&target, &unusable, Instant::now()).probe.is_none(),
            "the stale seed leaves with the unusable stored properties"
        );

        let runtime =
            stored_member("solis", "2", 1, 102, r#"{"codec_name":"h264","width":1920,"height":1080}"#, 4_500_000);
        index.patch_probe(&member_key(&runtime), Some(r#"{"codec_name":"hevc","width":1280,"height":720}"#), 3_000);
        let runtime_unusable = test_member("solis", "2", 1, 102);
        index.seed_stored_probe(&runtime_unusable);
        let probe = index.health(&target, &runtime, Instant::now()).probe.expect("runtime probe survives");
        assert_eq!(probe.resolution, VideoResolution::P720, "a runtime entry survives unusable stored properties");
    }

    #[test]
    fn audio_only_runtime_patch_keeps_seeded_video_refreshable() {
        let index = MemberHealthIndex::new(CircuitPolicy::default());
        let target: Arc<str> = "Main".into();
        let seeded =
            stored_member("solis", "1", 1, 101, r#"{"codec_name":"h264","width":1920,"height":1080}"#, 4_500_000);
        index.seed_stored_probe(&seeded);
        index.patch_probe_audio(&member_key(&seeded), Some(r#"[{"codec_name":"aac","channels":2}]"#));

        let refreshed =
            stored_member("solis", "1", 1, 101, r#"{"codec_name":"hevc","width":1280,"height":720}"#, 3_000_000);
        index.seed_stored_probe(&refreshed);
        let probe = index.health(&target, &refreshed, Instant::now()).probe.expect("probe");
        assert_eq!(probe.resolution, VideoResolution::P720, "seeded video fields refresh after an audio-only patch");
        assert_eq!(probe.audio_codec, AudioCodec::AAC, "the runtime audio result stays");
    }

    #[test]
    fn stale_missing_member_guard_does_not_count_against_recreated_entry() {
        let index = MemberHealthIndex::new(
            CircuitPolicy::new(5, Duration::from_secs(60), Duration::from_secs(600))
                .with_input(2, Duration::from_secs(120)),
        );
        let t0 = Instant::now();
        index.record_classified_failure(&(Arc::from("solis"), Arc::from("1")), FailureClass::Transport, t0);
        index.record_classified_failure(&(Arc::from("solis"), Arc::from("2")), FailureClass::Transport, t0);
        let target: MemberKey = (Arc::from("solis"), Arc::from("3"));
        let t1 = t0 + Duration::from_secs(61);
        let CircuitAdmission::HalfOpen(stale_guard) = index.admit(&target, t1) else { panic!("expected half-open") };
        assert_eq!(stale_guard.member_gen, 0);

        // The entry is created, pruned as departed, and recreated before
        // the stale trial resolves.
        index.record_classified_failure(&target, FailureClass::Transport, t1);
        index.set_member_keys(HashSet::new());
        assert!(index.shared.circuits.get(&target).is_none(), "closed departed entry prunes");
        index.record_classified_failure(&target, FailureClass::Transport, t1);
        assert_eq!(index.shared.circuits.get(&target).expect("recreated entry").failures, 1);

        index.record_classified_failure_with(stale_guard, FailureClass::Transport, t1);
        assert_eq!(
            index.shared.circuits.get(&target).expect("member entry").failures,
            1,
            "a stale trial from the previous incarnation must not count"
        );
    }

    #[test]
    fn reset_between_member_and_input_legs_fences_stale_input_failure() {
        use std::sync::atomic::Ordering;
        let policy = CircuitPolicy::new(1, Duration::from_secs(60), Duration::from_secs(600))
            .with_input(2, Duration::from_secs(120));
        let index = Arc::new(MemberHealthIndex::new(policy));
        let key_a: MemberKey = ("sensio".into(), "1".into());
        let key_b: MemberKey = ("sensio".into(), "2".into());
        let sink = Arc::new(ResetOnCircuitSink {
            index: Arc::clone(&index),
            key: key_a.clone(),
            armed: std::sync::atomic::AtomicBool::new(false),
            done: std::sync::atomic::AtomicBool::new(false),
        });
        index.set_event_sink(sink.clone());
        let t0 = Instant::now();
        index.record_classified_failure(&key_b, FailureClass::Transport, t0);
        index.record_failure(&key_a, t0);
        let t1 = t0 + Duration::from_secs(61);
        let CircuitAdmission::HalfOpen(guard) = index.admit(&key_a, t1) else { panic!("expected a half-open trial") };
        sink.armed.store(true, Ordering::Relaxed);
        index.record_classified_failure_with(guard, FailureClass::Transport, t1);
        assert_eq!(
            index.input_circuit_view("sensio", t1),
            CircuitView::Closed,
            "the reset fences the stale trial from reopening the input"
        );
    }

    #[test]
    fn qos_lookup_uses_provider_id_or_target_member() {
        let index = MemberHealthIndex::new(CircuitPolicy::default());
        let target: Arc<str> = "Main".into();
        let xtream = test_member("solis", "1", 1, 101);
        let m3u = test_member("m3u-in", "chan-a", 0, 202);
        index.replace_qos([
            (QosKey::Provider { input: "solis".into(), provider_id: 1 }, qos(80, 70, 20)),
            (QosKey::Provider { input: "solis".into(), provider_id: 1 }, qos(40, 50, 90)),
            (QosKey::TargetMember { target: Arc::clone(&target), member_vid: 202 }, qos(66, 66, 50)),
        ]);
        let now = Instant::now();
        assert_eq!(index.health(&target, &xtream, now).qos.map(|q| q.score_24h), Some(40));
        assert_eq!(index.health(&target, &m3u, now).qos.map(|q| q.score_24h), Some(66));
    }

    #[test]
    fn probe_patch_keeps_qos() {
        let index = MemberHealthIndex::new(CircuitPolicy::default());
        let target: Arc<str> = "Main".into();
        let member = test_member("solis", "1", 1, 101);
        index.replace_qos([(QosKey::Provider { input: "solis".into(), provider_id: 1 }, qos(40, 50, 90))]);
        index.patch_probe(&member_key(&member), Some(r#"{"codec_name":"hevc","width":3840,"height":2160}"#), 12_000);
        let health = index.health(&target, &member, Instant::now());
        assert_eq!(health.qos.map(|q| q.score_24h), Some(40));
        let probe = health.probe.expect("probe");
        assert_eq!(probe.resolution, VideoResolution::P2160);
        assert_eq!(probe.codec, VideoCodec::H265);
        assert_eq!(probe.bitrate_kbps, 12_000);
    }

    #[test]
    fn audio_patch_sets_codec_channels_and_language() {
        let index = MemberHealthIndex::new(CircuitPolicy::default());
        let target: Arc<str> = "Main".into();
        let member = test_member("solis", "1", 1, 101);
        index.patch_probe(&member_key(&member), Some(r#"{"codec_name":"h264","width":1920,"height":1080}"#), 5_000);
        index.patch_probe_audio(
            &member_key(&member),
            Some(r#"[{"codec_name":"ac3","channels":6,"tags":{"language":"DEU"}}]"#),
        );
        let probe = index.health(&target, &member, Instant::now()).probe.expect("probe");
        assert_eq!(probe.codec, VideoCodec::H264);
        assert_eq!(probe.audio_codec, AudioCodec::AC3);
        assert_eq!(probe.audio_channels, AudioChannels::Surround51);
        assert_eq!(probe.audio_language.as_deref(), Some("deu"));
    }

    #[test]
    fn patch_probe_ignores_non_member_keys() {
        let index = MemberHealthIndex::new(CircuitPolicy::default());
        let target: Arc<str> = "Main".into();
        let member = test_member("solis", "1", 1, 101);
        let stranger = test_member("solis", "2", 2, 102);
        index.set_member_keys(std::iter::once(member_key(&member)).collect());
        index.patch_probe(&member_key(&stranger), Some(r#"{"codec_name":"h264","width":1920,"height":1080}"#), 5_000);
        index.patch_probe_audio(&member_key(&stranger), Some(r#"[{"codec_name":"aac","channels":2}]"#));
        assert!(index.health(&target, &stranger, Instant::now()).probe.is_none());
        index.patch_probe(&member_key(&member), Some(r#"{"codec_name":"h264","width":1920,"height":1080}"#), 5_000);
        assert!(index.health(&target, &member, Instant::now()).probe.is_some());
    }

    #[test]
    fn set_member_keys_prunes_probe_entries() {
        let index = MemberHealthIndex::new(CircuitPolicy::default());
        let target: Arc<str> = "Main".into();
        let kept = test_member("solis", "1", 1, 101);
        let dropped = test_member("korath", "1", 1, 102);
        for member in [&kept, &dropped] {
            index.patch_probe(&member_key(member), Some(r#"{"codec_name":"h264","width":1280,"height":720}"#), 3_000);
        }
        index.set_member_keys(std::iter::once(member_key(&kept)).collect());
        let now = Instant::now();
        assert!(index.health(&target, &kept, now).probe.is_some());
        assert!(index.health(&target, &dropped, now).probe.is_none());
    }

    #[test]
    fn reset_circuit_closes_open_member_emits_closed_and_keeps_qos() {
        let index = MemberHealthIndex::new(CircuitPolicy::new(1, Duration::from_secs(60), Duration::from_secs(60)));
        let sink = Arc::new(RecordingSink::default());
        index.set_event_sink(Arc::clone(&sink) as Arc<dyn shared::model::EventSink>);
        let target: Arc<str> = "Main".into();
        let member = test_member("solis", "1", 1, 101);
        let qos = QosPart { score_24h: 50, score_7d: 60, confidence: 70, failure_streak: 5 };
        index.replace_qos([(QosKey::Provider { input: "solis".into(), provider_id: 1 }, qos)]);
        let key = member_key(&member);
        let t0 = Instant::now();
        index.record_failure(&key, t0);
        assert_eq!(index.circuit_view(&key, t0), CircuitView::Open { remaining: Duration::from_secs(60) });

        index.reset_circuit(&key);

        assert_eq!(index.circuit_view(&key, t0), CircuitView::Closed);
        assert!(matches!(index.admit(&key, t0), CircuitAdmission::Closed));
        assert_eq!(index.health(&target, &member, t0).qos, Some(qos));
        let events = sink.events.lock().expect("sink lock");
        assert_eq!(events.len(), 2);
        match &events[1] {
            shared::model::EventMessage::FailoverGroupCircuitChanged { input_name, input_stream_id, state } => {
                assert_eq!(input_name.as_ref(), "solis");
                assert_eq!(input_stream_id.as_ref(), "1");
                assert_eq!(*state, CircuitState::Closed);
            }
            _ => panic!("expected circuit changed event"),
        }
    }

    #[test]
    fn reset_circuit_closes_input_circuit_that_pauses_member() {
        let index = MemberHealthIndex::new(
            CircuitPolicy::new(5, Duration::from_secs(60), Duration::from_secs(60))
                .with_input(2, Duration::from_secs(120)),
        );
        let t0 = Instant::now();
        let first = (Arc::from("solis"), Arc::from("1"));
        let second = (Arc::from("solis"), Arc::from("2"));
        index.record_classified_failure(&first, FailureClass::Transport, t0);
        index.record_classified_failure(&second, FailureClass::Transport, t0);
        assert_eq!(index.circuit_view(&first, t0), CircuitView::Open { remaining: Duration::from_secs(60) });

        index.reset_circuit(&first);

        assert_eq!(index.input_circuit_view("solis", t0), CircuitView::Closed);
        assert_eq!(index.circuit_view(&first, t0), CircuitView::Closed);
        assert!(matches!(index.admit(&second, t0), CircuitAdmission::Closed));
    }

    #[test]
    fn reset_circuit_emits_closed_when_only_input_circuit_open() {
        let index = MemberHealthIndex::new(
            CircuitPolicy::new(5, Duration::from_secs(60), Duration::from_secs(60))
                .with_input(2, Duration::from_secs(120)),
        );
        let sink = Arc::new(RecordingSink::default());
        index.set_event_sink(Arc::clone(&sink) as Arc<dyn shared::model::EventSink>);
        let t0 = Instant::now();
        let first = (Arc::from("solis"), Arc::from("1"));
        index.record_classified_failure(&first, FailureClass::Transport, t0);
        index.record_classified_failure(&(Arc::from("solis"), Arc::from("2")), FailureClass::Transport, t0);
        assert_eq!(sink.events.lock().expect("sink lock").len(), 0);

        index.reset_circuit(&first);

        let events = sink.events.lock().expect("sink lock");
        assert_eq!(events.len(), 1);
        match &events[0] {
            shared::model::EventMessage::FailoverGroupCircuitChanged { input_name, input_stream_id, state } => {
                assert_eq!(input_name.as_ref(), "solis");
                assert_eq!(input_stream_id.as_ref(), "1");
                assert_eq!(*state, CircuitState::Closed);
            }
            _ => panic!("expected circuit changed event"),
        }
    }

    #[test]
    fn circuit_view_member_open_beats_expired_input_half_open() {
        let index = MemberHealthIndex::new(
            CircuitPolicy::new(3, Duration::from_secs(60), Duration::from_secs(60))
                .with_input(2, Duration::from_secs(120)),
        );
        let t0 = Instant::now();
        let first = (Arc::from("solis"), Arc::from("1"));
        index.record_classified_failure(&first, FailureClass::Stream, t0);
        index.record_classified_failure(&first, FailureClass::Transport, t0);
        index.record_classified_failure(&(Arc::from("solis"), Arc::from("2")), FailureClass::Transport, t0);
        assert_eq!(index.input_circuit_view("solis", t0), CircuitView::Open { remaining: Duration::from_secs(60) });
        let t1 = t0 + Duration::from_secs(10);
        index.record_classified_failure(&first, FailureClass::Stream, t1);
        assert_eq!(
            index.circuit_view(&first, t0 + Duration::from_secs(65)),
            CircuitView::Open { remaining: Duration::from_secs(5) }
        );
    }

    #[test]
    fn reset_circuit_during_half_open_trial_stays_closed_when_guard_drops() {
        let index = MemberHealthIndex::new(CircuitPolicy::new(1, Duration::from_secs(1), Duration::from_secs(8)));
        let key = (Arc::from("solis"), Arc::from("1"));
        let t0 = Instant::now();
        index.record_failure(&key, t0);
        let CircuitAdmission::HalfOpen(guard) = index.admit(&key, t0 + Duration::from_secs(2)) else {
            panic!("expected half-open")
        };
        index.reset_circuit(&key);
        drop(guard);
        assert_eq!(index.circuit_view(&key, t0 + Duration::from_secs(2)), CircuitView::Closed);
        assert!(matches!(index.admit(&key, t0 + Duration::from_secs(2)), CircuitAdmission::Closed));
    }

    #[test]
    fn expired_open_member_circuit_reports_ready_for_trial() {
        let index = MemberHealthIndex::new(CircuitPolicy::new(1, Duration::from_secs(60), Duration::from_secs(60)));
        let key = (Arc::from("solis"), Arc::from("1"));
        let t0 = Instant::now();
        index.record_failure(&key, t0);
        assert_eq!(
            index.circuit_view(&key, t0 + Duration::from_secs(59)),
            CircuitView::Open { remaining: Duration::from_secs(1) }
        );
        assert_eq!(index.circuit_view(&key, t0 + Duration::from_secs(60)), CircuitView::HalfOpenInFlight);
        assert_eq!(index.circuit_view(&key, t0 + Duration::from_secs(61)), CircuitView::HalfOpenInFlight);
    }

    #[test]
    fn expired_open_input_circuit_reports_ready_for_trial() {
        let index = MemberHealthIndex::new(
            CircuitPolicy::new(5, Duration::from_secs(60), Duration::from_secs(60))
                .with_input(2, Duration::from_secs(120)),
        );
        let t0 = Instant::now();
        let first = (Arc::from("solis"), Arc::from("1"));
        index.record_classified_failure(&first, FailureClass::Transport, t0);
        index.record_classified_failure(&(Arc::from("solis"), Arc::from("2")), FailureClass::Transport, t0);
        assert_eq!(index.input_circuit_view("solis", t0), CircuitView::Open { remaining: Duration::from_secs(60) });
        let later = t0 + Duration::from_secs(61);
        assert_eq!(index.circuit_view(&first, later), CircuitView::HalfOpenInFlight);
        assert_eq!(index.input_circuit_view("solis", later), CircuitView::HalfOpenInFlight);
    }

    #[test]
    fn stale_trial_failure_racing_reset_stays_closed() {
        for _ in 0..2000 {
            let index = Arc::new(MemberHealthIndex::new(CircuitPolicy::new(
                1,
                Duration::from_secs(60),
                Duration::from_secs(60),
            )));
            let key: MemberKey = (Arc::from("solis"), Arc::from("1"));
            let t0 = Instant::now();
            index.record_failure(&key, t0);
            let t1 = t0 + Duration::from_secs(61);
            let CircuitAdmission::HalfOpen(guard) = index.admit(&key, t1) else { panic!("expected half-open") };
            let barrier = Arc::new(std::sync::Barrier::new(2));
            std::thread::scope(|scope| {
                let reset_index = Arc::clone(&index);
                let reset_barrier = Arc::clone(&barrier);
                let reset_key = key.clone();
                scope.spawn(move || {
                    reset_barrier.wait();
                    reset_index.reset_circuit(&reset_key);
                });
                let fail_index = Arc::clone(&index);
                scope.spawn(move || {
                    barrier.wait();
                    fail_index.record_failure_with(guard, t1);
                });
            });
            assert_eq!(index.circuit_view(&key, t1), CircuitView::Closed);
        }
    }

    #[test]
    fn uncounted_trial_failure_reverts_trial_without_wedging() {
        let index = MemberHealthIndex::new(CircuitPolicy::new(1, Duration::from_secs(60), Duration::from_secs(60)));
        let key: MemberKey = (Arc::from("veyra"), Arc::from("3"));
        let t0 = Instant::now();
        index.record_failure(&key, t0);
        let t1 = t0 + Duration::from_secs(61);
        let CircuitAdmission::HalfOpen(guard) = index.admit(&key, t1) else { panic!("expected half-open") };
        index.record_classified_failure_with(guard, FailureClass::Capacity, t1);
        assert!(matches!(index.admit(&key, t1), CircuitAdmission::HalfOpen(_)));

        let index = MemberHealthIndex::new(
            CircuitPolicy::new(5, Duration::from_secs(60), Duration::from_secs(60))
                .with_input(2, Duration::from_secs(120)),
        );
        let first: MemberKey = (Arc::from("solis"), Arc::from("1"));
        let second: MemberKey = (Arc::from("solis"), Arc::from("2"));
        index.record_classified_failure(&first, FailureClass::Transport, t0);
        index.record_classified_failure(&second, FailureClass::Transport, t0);
        let CircuitAdmission::HalfOpen(guard) = index.admit(&first, t1) else { panic!("expected half-open") };
        index.record_classified_failure_with(guard, FailureClass::Stream, t1);
        assert!(matches!(index.admit(&second, t1), CircuitAdmission::HalfOpen(_)));
    }

    #[test]
    fn input_trial_failure_counts_toward_member_threshold() {
        let index = MemberHealthIndex::new(
            CircuitPolicy::new(3, Duration::from_secs(60), Duration::from_secs(60))
                .with_input(2, Duration::from_secs(120)),
        );
        let t0 = Instant::now();
        index.record_classified_failure(&(Arc::from("solis"), Arc::from("1")), FailureClass::Transport, t0);
        index.record_classified_failure(&(Arc::from("solis"), Arc::from("2")), FailureClass::Transport, t0);
        let target: MemberKey = (Arc::from("solis"), Arc::from("3"));
        let t1 = t0 + Duration::from_secs(61);
        let CircuitAdmission::HalfOpen(guard) = index.admit(&target, t1) else { panic!("expected half-open") };
        index.record_classified_failure_with(guard, FailureClass::Transport, t1);
        let entry = index.shared.circuits.get(&target).expect("member entry");
        assert_eq!(entry.state, CircuitState::Closed);
        assert_eq!(entry.failures, 1);
        drop(entry);
        index.record_failure(&target, t1);
        let entry = index.shared.circuits.get(&target).expect("member entry");
        assert_eq!(entry.failures, 2);
        assert_eq!(entry.state, CircuitState::Closed);
        drop(entry);
        index.record_failure(&target, t1);
        assert_eq!(index.circuit_view(&target, t1), CircuitView::Open { remaining: Duration::from_secs(60) });
    }

    #[test]
    fn reset_of_a_missing_member_makes_its_input_only_trial_stale() {
        let index = MemberHealthIndex::new(
            CircuitPolicy::new(1, Duration::from_secs(60), Duration::from_secs(60))
                .with_input(2, Duration::from_secs(120)),
        );
        let t0 = Instant::now();
        index.record_classified_failure(&(Arc::from("solis"), Arc::from("1")), FailureClass::Transport, t0);
        index.record_classified_failure(&(Arc::from("solis"), Arc::from("2")), FailureClass::Transport, t0);
        let target: MemberKey = (Arc::from("solis"), Arc::from("3"));
        let t1 = t0 + Duration::from_secs(61);
        let CircuitAdmission::HalfOpen(stale) = index.admit(&target, t1) else { panic!("expected half-open") };
        assert_eq!(stale.member_gen, 0);

        index.reset_circuit(&target);
        index.record_classified_failure_with(stale, FailureClass::Transport, t1);

        assert_eq!(index.circuit_view(&target, t1), CircuitView::Closed);
    }

    #[test]
    fn reset_identity_survives_pruning_while_an_earlier_guard_can_still_settle() {
        let index = MemberHealthIndex::new(
            CircuitPolicy::new(5, Duration::from_secs(60), Duration::from_secs(60))
                .with_input(2, Duration::from_secs(120)),
        );
        let t0 = Instant::now();
        index.record_classified_failure(&(Arc::from("solis"), Arc::from("1")), FailureClass::Transport, t0);
        index.record_classified_failure(&(Arc::from("solis"), Arc::from("2")), FailureClass::Transport, t0);
        let target: MemberKey = (Arc::from("solis"), Arc::from("3"));
        let t1 = t0 + Duration::from_secs(61);
        let CircuitAdmission::HalfOpen(stale) = index.admit(&target, t1) else { panic!("expected half-open") };
        assert_eq!(stale.member_gen, 0);

        index.reset_circuit(&target);
        index.set_member_keys(HashSet::new());
        assert!(index.shared.circuits.get(&target).is_none(), "the closed departed entry prunes");

        index.record_classified_failure_with(stale, FailureClass::Transport, t1);
        assert!(
            index.shared.circuits.get(&target).is_none(),
            "the stale guard must not recreate a member entry after the reset identity pruned"
        );

        index.set_member_keys(HashSet::new());
        assert_eq!(index.shared.absent_member_gen(&target), 0, "the settled guard releases the kept identity");
    }

    #[test]
    fn stale_member_only_trial_failure_does_not_count_for_the_input() {
        let index = MemberHealthIndex::new(
            CircuitPolicy::new(1, Duration::from_secs(60), Duration::from_secs(60))
                .with_input(3, Duration::from_secs(120)),
        );
        let first: MemberKey = (Arc::from("solis"), Arc::from("1"));
        let second: MemberKey = (Arc::from("solis"), Arc::from("2"));
        let t0 = Instant::now();
        index.record_classified_failure(&first, FailureClass::Transport, t0);
        let t1 = t0 + Duration::from_secs(61);
        let CircuitAdmission::HalfOpen(stale) = index.admit(&first, t1) else { panic!("expected half-open") };
        assert_eq!(stale.input_gen, None);

        index.reset_circuit(&first);
        index.record_classified_failure(&second, FailureClass::Transport, t1);
        index.record_classified_failure_with(stale, FailureClass::Transport, t1);

        let input = index.shared.input_circuits.get("solis").expect("input entry");
        assert_eq!(input.circuit.state, CircuitState::Closed);
    }

    #[test]
    fn refresh_prunes_departed_entries_whose_open_period_expired() {
        let index = MemberHealthIndex::new(CircuitPolicy::new(1, Duration::from_secs(60), Duration::from_secs(60)));
        let expired: MemberKey = (Arc::from("veyra"), Arc::from("1"));
        let open: MemberKey = (Arc::from("veyra"), Arc::from("2"));
        let long_ago = Instant::now().checked_sub(Duration::from_secs(600)).expect("instant in the past");
        index.record_failure(&expired, long_ago);
        index.record_failure(&open, Instant::now());

        index.set_member_keys(HashSet::new());

        assert!(index.shared.circuits.get(&expired).is_none());
        assert!(index.shared.circuits.get(&open).is_some());
    }

    #[test]
    fn input_only_admit_skips_member_entry_and_refresh_prunes_closed_entries() {
        let index = MemberHealthIndex::new(
            CircuitPolicy::new(5, Duration::from_secs(60), Duration::from_secs(60))
                .with_input(2, Duration::from_secs(120)),
        );
        let t0 = Instant::now();
        index.record_classified_failure(&(Arc::from("solis"), Arc::from("1")), FailureClass::Transport, t0);
        index.record_classified_failure(&(Arc::from("solis"), Arc::from("2")), FailureClass::Transport, t0);
        let target: MemberKey = (Arc::from("solis"), Arc::from("3"));
        let t1 = t0 + Duration::from_secs(61);
        let CircuitAdmission::HalfOpen(guard) = index.admit(&target, t1) else { panic!("expected half-open") };
        assert_eq!(guard.member_gen, 0);
        assert!(index.shared.circuits.get(&target).is_none());
        drop(guard);

        let kept: MemberKey = (Arc::from("veyra"), Arc::from("1"));
        let dropped: MemberKey = (Arc::from("veyra"), Arc::from("2"));
        index.record_failure(&kept, t0);
        index.record_failure(&dropped, t0);
        index.set_member_keys(std::iter::once(kept.clone()).collect());
        assert!(index.shared.circuits.get(&kept).is_some());
        assert!(index.shared.circuits.get(&dropped).is_none());
    }

    #[test]
    fn revert_input_trial_with_stale_generation_keeps_current_trial() {
        let index = MemberHealthIndex::new(
            CircuitPolicy::new(5, Duration::from_secs(60), Duration::from_secs(60))
                .with_input(2, Duration::from_secs(120)),
        );
        let first: MemberKey = (Arc::from("solis"), Arc::from("1"));
        let second: MemberKey = (Arc::from("solis"), Arc::from("2"));
        let third: MemberKey = (Arc::from("solis"), Arc::from("3"));
        let input: Arc<str> = Arc::from("solis");
        let t0 = Instant::now();
        index.record_classified_failure(&first, FailureClass::Transport, t0);
        index.record_classified_failure(&second, FailureClass::Transport, t0);
        let t1 = t0 + Duration::from_secs(61);
        let CircuitAdmission::HalfOpen(stale) = index.admit(&first, t1) else { panic!("expected half-open") };
        let stale_gen = stale.input_gen.expect("input trial generation");
        index.reset_circuit(&first);
        index.record_classified_failure(&first, FailureClass::Transport, t1);
        index.record_classified_failure(&second, FailureClass::Transport, t1);
        let t2 = t1 + Duration::from_secs(61);
        let CircuitAdmission::HalfOpen(current) = index.admit(&first, t2) else { panic!("expected half-open") };
        let current_gen = current.input_gen.expect("input trial generation");
        assert_ne!(stale_gen, current_gen);
        index.revert_input_trial(&input, stale_gen, t2);
        assert!(matches!(index.admit(&third, t2), CircuitAdmission::Open));
        index.revert_input_trial(&input, current_gen, t2);
        assert!(matches!(index.admit(&third, t2), CircuitAdmission::HalfOpen(_)));
    }
}
