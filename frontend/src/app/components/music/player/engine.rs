use super::queue::{
    format_track_time, should_scrobble, MusicQueue, QueueSyncDebouncer, SeekCoalescer, PRELOAD_REMAINING_SECS,
    QUEUE_SYNC_DEBOUNCE_MS, SEEK_COALESCE_MS,
};
use crate::services::{cover_url_with_size, media_url_with_param, MusicService, STAR_KIND_TRACK};
use gloo_storage::{LocalStorage, Storage};
use gloo_timers::callback::{Interval, Timeout};
use log::warn;
use shared::model::{MusicScrobbleRequestDto, MusicTrackDto};
use std::{
    cell::RefCell,
    rc::{Rc, Weak},
};
use wasm_bindgen::{closure::Closure, JsCast, JsValue};
use web_sys::{window, Event, HtmlAudioElement};
use yew::{platform::spawn_local, Callback};

/// Local storage key of the persisted music volume.
pub const VOLUME_STORAGE_KEY: &str = "tuliprox.music.volume";
const TICK_MS: u32 = 250;
const TRANSCODE_FORMAT: &str = "mp3";
const RESTART_THRESHOLD_SECS: f64 = 3.0;

/// Coarse player changes a subscriber can react to. Position ticks
/// arrive on their own event at most four times per second.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PlayerEvent {
    Track,
    Playback,
    Queue,
    Position,
    Volume,
}

/// One readable copy of the player state for rendering.
#[derive(Debug, Clone)]
pub struct PlayerSnapshot {
    pub queue: Vec<MusicTrackDto>,
    pub current_index: Option<usize>,
    pub current_track: Option<MusicTrackDto>,
    pub playing: bool,
    pub position_secs: f64,
    pub duration_secs: f64,
    pub volume: f64,
    pub muted: bool,
    pub shuffle: bool,
}

impl PlayerSnapshot {
    #[must_use]
    pub fn seek_aria_value_text(&self) -> String {
        format!("{} / {}", format_track_time(self.position_secs), format_track_time(self.effective_duration_secs()))
    }

    #[must_use]
    pub fn effective_duration_secs(&self) -> f64 {
        if self.duration_secs > 0.0 {
            self.duration_secs
        } else {
            self.current_track.as_ref().and_then(|track| track.duration_secs).map_or(0.0, |secs| secs as f64)
        }
    }
}

/// Clamps a seek target into the track. An unknown duration only
/// floors the target at zero.
fn clamp_seek_target(secs: f64, duration_secs: f64) -> f64 {
    if duration_secs > 0.0 {
        secs.clamp(0.0, duration_secs)
    } else {
        secs.max(0.0)
    }
}

/// The duration a seek clamps to: the measured stream duration
/// when known, else the track metadata.
fn seek_duration_locked(state: &EngineState) -> f64 {
    if state.duration_secs > 0.0 {
        state.duration_secs
    } else {
        state.queue.current_track().and_then(|track| track.duration_secs).map_or(0.0, |value| value as f64)
    }
}

/// Clamps a volume to the range the audio elements accept.
pub fn clamp_volume(volume: f64) -> f64 {
    if volume.is_finite() {
        volume.clamp(0.0, 1.0)
    } else {
        1.0
    }
}

fn stored_volume() -> f64 { LocalStorage::get::<f64>(VOLUME_STORAGE_KEY).map_or(1.0, clamp_volume) }

fn now_ms() -> i64 { js_sys::Date::now() as i64 }

#[derive(Debug, Clone)]
struct PreloadedNext {
    track_id: String,
    url: String,
    is_transcode: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum AudioEventKind {
    Ended,
    Error,
    LoadedMetadata,
}

struct EngineState {
    current_audio: Option<HtmlAudioElement>,
    next_audio: Option<HtmlAudioElement>,
    queue: MusicQueue,
    playing: bool,
    position_secs: f64,
    duration_secs: f64,
    volume: f64,
    muted: bool,
    generation: u64,
    current_stream_url: Option<String>,
    current_is_transcode: bool,
    remint_used: bool,
    pending_seek: Option<f64>,
    pending_play: bool,
    preload: Option<PreloadedNext>,
    loading_next: bool,
    scrobbled_track_id: Option<String>,
    debouncer: QueueSyncDebouncer,
    seek_coalescer: SeekCoalescer,
    seek_base: Option<f64>,
    seek_timeout: Option<Timeout>,
    position_preview: bool,
    sync_timeout: Option<Timeout>,
    tick_interval: Option<Interval>,
    listeners: Vec<(usize, Callback<PlayerEvent>)>,
    next_listener_id: usize,
    dom_closures: Vec<Closure<dyn FnMut(Event)>>,
    media_closures: Vec<Closure<dyn FnMut(JsValue)>>,
    restored: bool,
}

/// The music player engine. It owns the two audio elements and the
/// queue, and runs outside the Yew render loop: components read a
/// snapshot and re-render on the events the engine emits.
#[derive(Clone)]
pub struct MusicPlayerEngine {
    state: Rc<RefCell<EngineState>>,
    service: Rc<MusicService>,
}

impl MusicPlayerEngine {
    pub fn new(service: Rc<MusicService>) -> Self {
        let current_audio = create_audio_element();
        let next_audio = create_audio_element();
        let volume = stored_volume();
        apply_volume(current_audio.as_ref(), volume, false);
        apply_volume(next_audio.as_ref(), volume, false);
        let state = Rc::new(RefCell::new(EngineState {
            current_audio,
            next_audio,
            queue: MusicQueue::new(),
            playing: false,
            position_secs: 0.0,
            duration_secs: 0.0,
            volume,
            muted: false,
            generation: 0,
            current_stream_url: None,
            current_is_transcode: false,
            remint_used: false,
            pending_seek: None,
            pending_play: false,
            preload: None,
            loading_next: false,
            scrobbled_track_id: None,
            debouncer: QueueSyncDebouncer::new(),
            seek_coalescer: SeekCoalescer::new(),
            seek_base: None,
            seek_timeout: None,
            position_preview: false,
            sync_timeout: None,
            tick_interval: None,
            listeners: Vec::new(),
            next_listener_id: 1,
            dom_closures: Vec::new(),
            media_closures: Vec::new(),
            restored: false,
        }));
        let engine = Self { state: state.clone(), service: service.clone() };
        engine.attach_audio_events();
        engine.start_tick_interval();
        engine.register_media_session_handlers();
        engine
    }

    fn from_state(state: Rc<RefCell<EngineState>>, service: Rc<MusicService>) -> Self { Self { state, service } }

    fn upgrade(weak: &Weak<RefCell<EngineState>>, service: &Rc<MusicService>) -> Option<Self> {
        weak.upgrade().map(|state| Self::from_state(state, Rc::clone(service)))
    }

    /// Registers a listener and returns its id for removal.
    pub fn subscribe(&self, callback: Callback<PlayerEvent>) -> usize {
        let mut state = self.state.borrow_mut();
        let id = state.next_listener_id;
        state.next_listener_id += 1;
        state.listeners.push((id, callback));
        id
    }

    pub fn unsubscribe(&self, id: usize) {
        self.state.borrow_mut().listeners.retain(|(listener_id, _)| *listener_id != id);
    }

    fn notify(&self, event: PlayerEvent) {
        let listeners: Vec<Callback<PlayerEvent>> =
            self.state.borrow().listeners.iter().map(|(_, callback)| callback.clone()).collect();
        for callback in listeners {
            callback.emit(event);
        }
    }

    #[must_use]
    pub fn snapshot(&self) -> PlayerSnapshot {
        let state = self.state.borrow();
        PlayerSnapshot {
            queue: state.queue.tracks().to_vec(),
            current_index: state.queue.current_index(),
            current_track: state.queue.current_track().cloned(),
            playing: state.playing,
            position_secs: state.position_secs,
            duration_secs: state.duration_secs,
            volume: if state.muted { 0.0 } else { state.volume },
            muted: state.muted,
            shuffle: state.queue.is_shuffle(),
        }
    }

    /// Marks the queue for the debounced server write. The timeout
    /// restarts with every change, so a burst writes only once and
    /// always with the newest snapshot.
    fn schedule_queue_sync(&self) {
        {
            let mut state = self.state.borrow_mut();
            let dto = state.queue.to_dto(Self::position_ms_locked(&state));
            state.debouncer.schedule(dto, now_ms());
        }
        let weak: Weak<RefCell<EngineState>> = Rc::downgrade(&self.state);
        let service = self.service.clone();
        let timeout = Timeout::new(u32::try_from(QUEUE_SYNC_DEBOUNCE_MS).unwrap_or(2000), move || {
            if let Some(engine) = Self::upgrade(&weak, &service) {
                engine.flush_queue_sync();
            }
        });
        self.state.borrow_mut().sync_timeout = Some(timeout);
    }

    fn position_ms_locked(state: &EngineState) -> i64 {
        if state.position_secs.is_finite() && state.position_secs > 0.0 {
            (state.position_secs * 1000.0) as i64
        } else {
            0
        }
    }

    fn flush_queue_sync(&self) {
        let snapshot = self.state.borrow_mut().debouncer.take_due(now_ms());
        let Some(snapshot) = snapshot else { return };
        let service = self.service.clone();
        spawn_local(async move {
            if let Err(err) = service.put_queue(&snapshot).await {
                warn!("music queue sync failed: {err}");
            }
        });
    }

    fn current_track_locked(state: &EngineState) -> Option<MusicTrackDto> { state.queue.current_track().cloned() }

    /// Clears the per-track playback flags after a track change.
    fn reset_track_flags_locked(state: &mut EngineState) {
        state.position_secs = 0.0;
        state.duration_secs =
            state.queue.current_track().and_then(|track| track.duration_secs).map_or(0.0, |secs| secs as f64);
        state.current_stream_url = None;
        state.current_is_transcode = false;
        state.remint_used = false;
        state.pending_seek = None;
        state.pending_play = false;
        state.preload = None;
        state.scrobbled_track_id = None;
        state.seek_coalescer.cancel();
        state.seek_base = None;
        state.seek_timeout = None;
        state.position_preview = false;
    }

    /// Whether the browser cannot play the track format itself, so
    /// playback has to transcode through ffmpeg.
    fn needs_transcode(track: &MusicTrackDto, audio: Option<&HtmlAudioElement>) -> bool {
        let Some(audio) = audio else { return false };
        track.content_type.as_deref().is_some_and(|content_type| audio.can_play_type(content_type).is_empty())
    }

    /// Mints the stream URL of the current track and loads it into
    /// the current audio element. A pending seek survives the load:
    /// transcoded playback carries it as `time_offset`, regular
    /// playback applies it to `currentTime` once metadata arrives.
    fn load_current_track(&self, autoplay: bool, seek_to: Option<f64>) {
        let (track, generation) = {
            let mut state = self.state.borrow_mut();
            state.generation += 1;
            state.pending_seek = seek_to;
            state.pending_play = autoplay;
            state.playing = autoplay;
            let track = Self::current_track_locked(&state);
            (track, state.generation)
        };
        let Some(track) = track else { return };
        self.update_media_session();
        let service = self.service.clone();
        let engine = self.clone();
        spawn_local(async move {
            let transcode = {
                let state = engine.state.borrow();
                Self::needs_transcode(&track, state.current_audio.as_ref())
            };
            let format = transcode.then_some(TRANSCODE_FORMAT);
            let minted = service.get_stream_url(&track.id, format, None).await;
            let stream = match minted {
                Ok(Some(stream)) => stream,
                Ok(None) => return,
                Err(err) => {
                    warn!("music stream url failed: {err}");
                    return;
                }
            };
            let should_report = {
                let mut state = engine.state.borrow_mut();
                if state.generation != generation
                    || Self::current_track_locked(&state).is_none_or(|now| now.id != track.id)
                {
                    return;
                }
                state.current_stream_url = Some(stream.url.clone());
                state.current_is_transcode = transcode;
                let src = match (transcode, state.pending_seek) {
                    (true, Some(seek)) => media_url_with_param(&stream.url, "time_offset", &format!("{seek:.0}")),
                    _ => stream.url.clone(),
                };
                if let Some(audio) = state.current_audio.clone() {
                    audio.set_src(&src);
                    audio.load();
                }
                state.pending_play
            };
            if should_report {
                engine.report_now_playing(&track.id);
            }
            engine.notify(PlayerEvent::Track);
        });
    }

    fn report_now_playing(&self, track_id: &str) {
        let service = self.service.clone();
        let track_id = track_id.to_string();
        spawn_local(async move {
            let body = MusicScrobbleRequestDto { time_ms: Some(now_ms()) };
            let _ = service.post_now_playing(&track_id, &body).await;
        });
    }

    fn report_scrobble(&self, track_id: &str) {
        let service = self.service.clone();
        let track_id = track_id.to_string();
        spawn_local(async move {
            let body = MusicScrobbleRequestDto { time_ms: Some(now_ms()) };
            let _ = service.post_scrobble(&track_id, &body).await;
        });
    }

    /// Replaces the queue with a list and plays the chosen track.
    pub fn play_now(&self, tracks: Vec<MusicTrackDto>, start_index: usize) {
        if tracks.is_empty() {
            return;
        }
        {
            let mut state = self.state.borrow_mut();
            state.queue.play_now(tracks, start_index);
            Self::reset_track_flags_locked(&mut state);
        }
        self.notify(PlayerEvent::Queue);
        self.notify(PlayerEvent::Track);
        self.load_current_track(true, None);
        self.schedule_queue_sync();
    }

    /// Plays the track at a queue position.
    pub fn play_at(&self, index: usize) {
        {
            let mut state = self.state.borrow_mut();
            if state.queue.jump_to(index).is_none() {
                return;
            }
            Self::reset_track_flags_locked(&mut state);
        }
        self.notify(PlayerEvent::Track);
        self.load_current_track(true, None);
        self.schedule_queue_sync();
    }

    /// Inserts a track after the current one. On an empty queue the
    /// track becomes current and starts playing.
    pub fn play_next(&self, track: MusicTrackDto) {
        let was_empty = self.state.borrow().queue.is_empty();
        self.state.borrow_mut().queue.play_next(track);
        self.notify(PlayerEvent::Queue);
        if was_empty {
            self.load_current_track(true, None);
        }
        self.schedule_queue_sync();
    }

    /// Appends a track to the queue. On an empty queue the track
    /// becomes current and loads paused.
    pub fn add_to_queue(&self, track: MusicTrackDto) {
        let was_empty = self.state.borrow().queue.is_empty();
        self.state.borrow_mut().queue.add_to_queue(track);
        self.notify(PlayerEvent::Queue);
        if was_empty {
            self.load_current_track(false, None);
        }
        self.schedule_queue_sync();
    }

    /// Replaces the queue and keeps the current position. A changed
    /// current track reloads and keeps the playing state.
    #[allow(dead_code)]
    pub fn replace_queue(&self, tracks: Vec<MusicTrackDto>) {
        let (previous_id, was_playing) = {
            let state = self.state.borrow();
            (Self::current_track_locked(&state).map(|track| track.id), state.playing)
        };
        let current_id = {
            let mut state = self.state.borrow_mut();
            state.queue.replace_queue(tracks);
            Self::current_track_locked(&state).map(|track| track.id)
        };
        self.notify(PlayerEvent::Queue);
        if current_id != previous_id {
            self.state.borrow_mut().preload = None;
            self.notify(PlayerEvent::Track);
            self.load_current_track(was_playing, None);
        }
        self.schedule_queue_sync();
    }

    /// Moves a queue entry and persists the new order.
    pub fn move_in_queue(&self, from: usize, to: usize) {
        if self.state.borrow_mut().queue.move_track(from, to) {
            self.state.borrow_mut().loading_next = false;
            self.state.borrow_mut().preload = None;
            self.notify(PlayerEvent::Queue);
            self.schedule_queue_sync();
        }
    }

    /// Removes one queue entry. Removing the current track loads
    /// the track that slid into its place with the playing state
    /// kept; removing the only track stops playback.
    pub fn remove_from_queue(&self, index: usize) {
        let (removed, was_current, was_playing, now_empty) = {
            let mut state = self.state.borrow_mut();
            let was_current = state.queue.current_index() == Some(index);
            let was_playing = state.playing;
            let removed = state.queue.remove_at(index).is_some();
            (removed, was_current, was_playing, state.queue.is_empty())
        };
        if !removed {
            return;
        }
        {
            let mut state = self.state.borrow_mut();
            state.loading_next = false;
            state.preload = None;
            if was_current && now_empty {
                state.playing = false;
                state.pending_play = false;
                if let Some(audio) = state.current_audio.clone() {
                    let _ = audio.pause();
                }
            }
        }
        self.notify(PlayerEvent::Queue);
        if was_current {
            self.notify(PlayerEvent::Track);
            if !now_empty {
                self.load_current_track(was_playing, None);
            }
        }
        self.schedule_queue_sync();
    }

    /// Drops every track after the current one.
    pub fn clear_upcoming(&self) {
        if self.state.borrow_mut().queue.clear_upcoming() > 0 {
            self.state.borrow_mut().loading_next = false;
            self.state.borrow_mut().preload = None;
            self.notify(PlayerEvent::Queue);
            self.schedule_queue_sync();
        }
    }

    pub fn toggle_play_pause(&self) {
        if self.snapshot().playing {
            self.pause();
        } else {
            self.play();
        }
    }

    pub fn play(&self) {
        let (track, needs_load, position) = {
            let state = self.state.borrow();
            (Self::current_track_locked(&state), state.current_stream_url.is_none(), state.position_secs)
        };
        if track.is_none() {
            return;
        }
        if needs_load {
            let seek = (position > 0.0).then_some(position);
            self.load_current_track(true, seek);
        } else {
            {
                let mut state = self.state.borrow_mut();
                state.playing = true;
                state.pending_play = true;
            }
            if let Some(audio) = self.state.borrow().current_audio.clone() {
                let _ = audio.play();
            }
            self.update_media_session();
            self.notify(PlayerEvent::Playback);
        }
        self.schedule_queue_sync();
    }

    pub fn pause(&self) {
        {
            let mut state = self.state.borrow_mut();
            state.playing = false;
            state.pending_play = false;
            if let Some(audio) = state.current_audio.clone() {
                let _ = audio.pause();
            }
        }
        self.update_media_session();
        self.notify(PlayerEvent::Playback);
        self.schedule_queue_sync();
    }

    pub fn next(&self) {
        let moved = {
            let mut state = self.state.borrow_mut();
            let moved = state.queue.advance_next().is_some();
            if moved {
                Self::reset_track_flags_locked(&mut state);
            }
            moved
        };
        if !moved {
            return;
        }
        self.notify(PlayerEvent::Track);
        self.load_current_track(true, None);
        self.schedule_queue_sync();
    }

    pub fn previous(&self) {
        if self.state.borrow().position_secs > RESTART_THRESHOLD_SECS {
            self.seek_to(0.0);
            return;
        }
        let moved = {
            let mut state = self.state.borrow_mut();
            let moved = state.queue.retreat_previous().is_some();
            if moved {
                Self::reset_track_flags_locked(&mut state);
            }
            moved
        };
        if !moved {
            return;
        }
        self.notify(PlayerEvent::Track);
        self.load_current_track(true, None);
        self.schedule_queue_sync();
    }

    /// Shows a seek position without seeking: slider drags move
    /// only the displayed position until the release seeks. The
    /// position tick leaves a previewed position untouched.
    pub fn preview_position(&self, secs: f64) {
        if !secs.is_finite() {
            return;
        }
        {
            let mut state = self.state.borrow_mut();
            let duration = seek_duration_locked(&state);
            state.position_secs = clamp_seek_target(secs, duration);
            state.position_preview = true;
        }
        self.notify(PlayerEvent::Position);
    }

    /// Seeks to a position in seconds. Transcoded playback reloads
    /// the stream with `time_offset`; regular playback moves the
    /// audio position directly. A direct seek drops any coalescing
    /// keyboard burst still waiting.
    pub fn seek_to(&self, secs: f64) {
        if !secs.is_finite() {
            return;
        }
        let (target, is_transcode, has_stream, was_playing) = {
            let mut state = self.state.borrow_mut();
            state.seek_coalescer.cancel();
            state.seek_base = None;
            state.seek_timeout = None;
            state.position_preview = false;
            let target = clamp_seek_target(secs, seek_duration_locked(&state));
            (target, state.current_is_transcode, state.current_stream_url.is_some(), state.playing)
        };
        self.state.borrow_mut().position_secs = target;
        if is_transcode && has_stream {
            self.load_current_track(was_playing, Some(target));
        } else if let Some(audio) = self.state.borrow().current_audio.clone() {
            audio.set_current_time(target);
        }
        self.notify(PlayerEvent::Position);
        self.schedule_queue_sync();
    }

    /// Seeks by a delta from the keyboard. The displayed position
    /// moves right away, but repeated keys inside one coalesce
    /// window add up and seek once when the window passes.
    pub fn seek_by(&self, delta_secs: f64) {
        if !delta_secs.is_finite() || delta_secs == 0.0 {
            return;
        }
        let burst_opened = {
            let mut state = self.state.borrow_mut();
            let opening = !state.seek_coalescer.is_active();
            if opening {
                state.seek_base = Some(state.position_secs);
            }
            state.seek_coalescer.push(delta_secs, now_ms());
            let base = state.seek_base.unwrap_or(state.position_secs);
            let pending = state.seek_coalescer.pending_delta();
            let duration = seek_duration_locked(&state);
            state.position_secs = clamp_seek_target(base + pending, duration);
            state.position_preview = true;
            opening
        };
        self.notify(PlayerEvent::Position);
        if burst_opened {
            self.schedule_seek_flush();
        }
    }

    fn schedule_seek_flush(&self) {
        let weak: Weak<RefCell<EngineState>> = Rc::downgrade(&self.state);
        let service = self.service.clone();
        let timeout = Timeout::new(u32::try_from(SEEK_COALESCE_MS).unwrap_or(400), move || {
            if let Some(engine) = Self::upgrade(&weak, &service) {
                engine.flush_coalesced_seek();
            }
        });
        self.state.borrow_mut().seek_timeout = Some(timeout);
    }

    /// Seeks once to the end of a coalesced keyboard burst. A
    /// burst that cancels out needs no seek: playback never moved.
    fn flush_coalesced_seek(&self) {
        let (base, delta) = {
            let mut state = self.state.borrow_mut();
            let Some(delta) = state.seek_coalescer.take_due(now_ms()) else { return };
            (state.seek_base.take(), delta)
        };
        if delta == 0.0 {
            self.state.borrow_mut().position_preview = false;
            return;
        }
        let Some(base) = base else { return };
        self.seek_to(base + delta);
    }

    pub fn set_volume(&self, volume: f64) {
        let volume = clamp_volume(volume);
        {
            let mut state = self.state.borrow_mut();
            state.volume = volume;
            if volume > 0.0 {
                state.muted = false;
            }
            apply_volume(state.current_audio.as_ref(), state.volume, state.muted);
            apply_volume(state.next_audio.as_ref(), state.volume, state.muted);
        }
        if let Err(err) = LocalStorage::set(VOLUME_STORAGE_KEY, volume) {
            warn!("music volume persist failed: {err:?}");
        }
        self.notify(PlayerEvent::Volume);
    }

    pub fn toggle_mute(&self) {
        {
            let mut state = self.state.borrow_mut();
            state.muted = !state.muted;
            apply_volume(state.current_audio.as_ref(), state.volume, state.muted);
            apply_volume(state.next_audio.as_ref(), state.volume, state.muted);
        }
        self.notify(PlayerEvent::Volume);
    }

    /// Turns shuffle on or off. Turning it on shuffles the queue
    /// with the current track first.
    pub fn set_shuffle(&self, enabled: bool) {
        if enabled {
            let seed = now_ms() as u64;
            let mut state = self.state.borrow_mut();
            state.queue.shuffle_upcoming(seed);
            state.preload = None;
            state.loading_next = false;
        } else {
            self.state.borrow_mut().queue.set_shuffle(false);
        }
        self.notify(PlayerEvent::Queue);
        self.schedule_queue_sync();
    }

    /// Stars or unstars the current track on the server and updates
    /// every copy of it in the queue on success.
    pub fn toggle_star_current(&self) {
        let Some(track) = Self::current_track_locked(&self.state.borrow()) else { return };
        let service = self.service.clone();
        let engine = self.clone();
        spawn_local(async move {
            let result = if track.starred {
                service.unstar(STAR_KIND_TRACK, &track.id).await
            } else {
                service.star(STAR_KIND_TRACK, &track.id).await
            };
            if let Err(err) = result {
                warn!("music star toggle failed: {err}");
                return;
            }
            engine.state.borrow_mut().queue.set_starred(&track.id, !track.starred);
            engine.notify(PlayerEvent::Track);
        });
    }

    /// Restores the saved queue once, paused at the saved position.
    /// The queue response carries the visible tracks and the
    /// remapped current index, so restoring needs no catalog scan.
    pub fn restore(&self) {
        if self.state.borrow().restored {
            return;
        }
        self.state.borrow_mut().restored = true;
        let service = self.service.clone();
        let engine = self.clone();
        spawn_local(async move {
            let saved = match service.get_queue().await {
                Ok(Some(queue)) if !queue.tracks.is_empty() => queue,
                _ => return,
            };
            let queue = MusicQueue::restore(&saved);
            if queue.is_empty() {
                return;
            }
            let position_secs = if saved.position_ms > 0 { saved.position_ms as f64 / 1000.0 } else { 0.0 };
            {
                let mut state = engine.state.borrow_mut();
                state.queue = queue;
                state.position_secs = position_secs;
                Self::reset_track_flags_locked(&mut state);
                state.position_secs = position_secs;
            }
            engine.notify(PlayerEvent::Queue);
            engine.notify(PlayerEvent::Track);
            engine.load_current_track(false, (position_secs > 0.0).then_some(position_secs));
        });
    }

    /// One position tick: refreshes the position from the audio
    /// element, notifies subscribers, starts the next preload in
    /// the last seconds and scrobbles a long enough heard track.
    fn on_tick(&self) {
        let scrobble_id = {
            let mut state = self.state.borrow_mut();
            if let Some(audio) = state.current_audio.clone() {
                let position = audio.current_time();
                if !state.position_preview && position.is_finite() && position >= 0.0 {
                    state.position_secs = position;
                }
                let duration = audio.duration();
                if duration.is_finite() && duration > 0.0 {
                    state.duration_secs = duration;
                }
            }
            let track = Self::current_track_locked(&state);
            track.and_then(|track| {
                let already = state.scrobbled_track_id.as_deref() == Some(track.id.as_str());
                if state.playing
                    && !state.position_preview
                    && !already
                    && should_scrobble(state.position_secs, track.duration_secs)
                {
                    state.scrobbled_track_id = Some(track.id.clone());
                    Some(track.id)
                } else {
                    None
                }
            })
        };
        if let Some(track_id) = scrobble_id {
            self.report_scrobble(&track_id);
        }
        if self.state.borrow().queue.current_track().is_some() {
            self.notify(PlayerEvent::Position);
        }
        self.maybe_preload_next();
    }

    fn maybe_preload_next(&self) {
        let next_track = {
            let state = self.state.borrow();
            if !state.playing || state.loading_next {
                return;
            }
            let duration = if state.duration_secs > 0.0 {
                state.duration_secs
            } else {
                state.queue.current_track().and_then(|track| track.duration_secs).map_or(0.0, |secs| secs as f64)
            };
            let remaining = duration - state.position_secs;
            if duration <= 0.0 || remaining < 0.0 || remaining > PRELOAD_REMAINING_SECS {
                return;
            }
            let Some(next_index) = state.queue.next_index() else { return };
            let Some(next) = state.queue.tracks().get(next_index).cloned() else { return };
            if state.preload.as_ref().is_some_and(|preload| preload.track_id == next.id) {
                return;
            }
            next
        };
        self.state.borrow_mut().loading_next = true;
        let service = self.service.clone();
        let engine = self.clone();
        let generation = self.state.borrow().generation;
        spawn_local(async move {
            let transcode = {
                let state = engine.state.borrow();
                Self::needs_transcode(&next_track, state.next_audio.as_ref())
            };
            let format = transcode.then_some(TRANSCODE_FORMAT);
            let minted = service.get_stream_url(&next_track.id, format, None).await;
            {
                let mut state = engine.state.borrow_mut();
                state.loading_next = false;
                if state.generation != generation {
                    return;
                }
                let still_next = state
                    .queue
                    .next_index()
                    .and_then(|index| state.queue.tracks().get(index))
                    .is_some_and(|track| track.id == next_track.id);
                if !still_next {
                    return;
                }
                if let Ok(Some(stream)) = minted {
                    if let Some(audio) = state.next_audio.clone() {
                        audio.set_src(&stream.url);
                        audio.load();
                    }
                    state.preload = Some(PreloadedNext {
                        track_id: next_track.id.clone(),
                        url: stream.url.clone(),
                        is_transcode: transcode,
                    });
                }
            }
        });
    }

    fn on_loaded_metadata(&self, fired: &HtmlAudioElement) {
        let mut should_play = false;
        {
            let mut state = self.state.borrow_mut();
            if !is_current_audio(&state, fired) {
                return;
            }
            let duration = fired.duration();
            if duration.is_finite() && duration > 0.0 {
                state.duration_secs = duration;
            }
            if state.current_is_transcode {
                state.pending_seek = None;
            } else if let Some(seek) = state.pending_seek.take() {
                fired.set_current_time(seek);
                state.position_secs = seek;
            }
            if state.pending_play {
                should_play = true;
                state.pending_play = false;
                state.playing = true;
            }
        }
        if should_play {
            let _ = fired.play();
            self.update_media_session();
            self.notify(PlayerEvent::Playback);
        }
    }

    fn on_ended(&self, fired: &HtmlAudioElement) {
        {
            let state = self.state.borrow();
            if !is_current_audio(&state, fired) {
                return;
            }
        }
        // A finished track counts for the scrobble threshold with
        // its full length, so a short track still scrobbles at the end.
        let scrobble_id = {
            let mut state = self.state.borrow_mut();
            let track = Self::current_track_locked(&state);
            track.and_then(|track| {
                let already = state.scrobbled_track_id.as_deref() == Some(track.id.as_str());
                let duration =
                    if state.duration_secs > 0.0 { Some(state.duration_secs as u64) } else { track.duration_secs };
                if !already && should_scrobble(duration.unwrap_or(0) as f64, duration) {
                    state.scrobbled_track_id = Some(track.id.clone());
                    Some(track.id)
                } else {
                    None
                }
            })
        };
        if let Some(track_id) = scrobble_id {
            self.report_scrobble(&track_id);
        }
        let advanced = {
            let mut state = self.state.borrow_mut();
            let moved = state.queue.advance_next().is_some();
            if moved {
                let next_id = Self::current_track_locked(&state).map(|track| track.id);
                let preloaded = state.preload.take().filter(|preload| Some(&preload.track_id) == next_id.as_ref());
                if let Some(preload) = preloaded {
                    let previous_audio = state.current_audio.take();
                    state.current_audio = state.next_audio.take();
                    state.next_audio = previous_audio;
                    state.current_stream_url = Some(preload.url);
                    state.current_is_transcode = preload.is_transcode;
                    state.remint_used = false;
                    state.pending_seek = None;
                    state.pending_play = true;
                    state.playing = true;
                    state.position_secs = 0.0;
                    state.duration_secs = Self::current_track_locked(&state)
                        .and_then(|track| track.duration_secs)
                        .map_or(0.0, |secs| secs as f64);
                    state.scrobbled_track_id = None;
                } else {
                    Self::reset_track_flags_locked(&mut state);
                }
            }
            moved
        };
        if !advanced {
            let mut state = self.state.borrow_mut();
            state.playing = false;
            state.position_secs = 0.0;
            drop(state);
            self.notify(PlayerEvent::Playback);
            self.schedule_queue_sync();
            return;
        }
        self.notify(PlayerEvent::Track);
        let swapped_preloaded = self.state.borrow().current_stream_url.is_some();
        if swapped_preloaded {
            if let Some(audio) = self.state.borrow().current_audio.clone() {
                let _ = audio.play();
            }
            self.update_media_session();
            if let Some(track) = Self::current_track_locked(&self.state.borrow()) {
                self.report_now_playing(&track.id);
            }
        } else {
            self.load_current_track(true, None);
        }
        self.schedule_queue_sync();
    }

    /// A media error mints the stream URL one more time and resumes
    /// at the previous position. Browsers hide the HTTP status of an
    /// audio error, so the event itself is the 401 or 403 signal.
    fn on_error(&self, fired: &HtmlAudioElement) {
        let (track, generation, saved_position, was_playing, is_transcode) = {
            let mut state = self.state.borrow_mut();
            if !is_current_audio(&state, fired) || state.remint_used || state.current_stream_url.is_none() {
                return;
            }
            let Some(track) = Self::current_track_locked(&state) else { return };
            state.remint_used = true;
            state.generation += 1;
            let from_audio = fired.current_time();
            let saved = if from_audio.is_finite() && from_audio > 0.0 { from_audio } else { state.position_secs };
            state.position_secs = saved;
            state.pending_seek = Some(saved);
            state.pending_play = state.playing;
            (track, state.generation, saved, state.playing, state.current_is_transcode)
        };
        let service = self.service.clone();
        let engine = self.clone();
        spawn_local(async move {
            let format = is_transcode.then_some(TRANSCODE_FORMAT);
            let minted = service.get_stream_url(&track.id, format, None).await;
            let stream = match minted {
                Ok(Some(stream)) => stream,
                _ => return,
            };
            {
                let mut state = engine.state.borrow_mut();
                if state.generation != generation
                    || Self::current_track_locked(&state).is_none_or(|now| now.id != track.id)
                {
                    return;
                }
                state.current_stream_url = Some(stream.url.clone());
                let src = if is_transcode {
                    media_url_with_param(&stream.url, "time_offset", &format!("{saved_position:.0}"))
                } else {
                    stream.url.clone()
                };
                if let Some(audio) = state.current_audio.clone() {
                    audio.set_src(&src);
                    audio.load();
                }
                state.pending_play = was_playing;
                state.pending_seek = Some(saved_position);
            }
            engine.notify(PlayerEvent::Position);
        });
    }

    fn attach_audio_events(&self) {
        let audios: Vec<HtmlAudioElement> =
            [self.state.borrow().current_audio.clone(), self.state.borrow().next_audio.clone()]
                .into_iter()
                .flatten()
                .collect();
        for audio in audios {
            for (event_name, kind) in [
                ("ended", AudioEventKind::Ended),
                ("error", AudioEventKind::Error),
                ("loadedmetadata", AudioEventKind::LoadedMetadata),
            ] {
                let weak: Weak<RefCell<EngineState>> = Rc::downgrade(&self.state);
                let service = self.service.clone();
                let fired = audio.clone();
                let closure = Closure::<dyn FnMut(Event)>::wrap(Box::new(move |_event: Event| {
                    if let Some(engine) = Self::upgrade(&weak, &service) {
                        match kind {
                            AudioEventKind::Ended => engine.on_ended(&fired),
                            AudioEventKind::Error => engine.on_error(&fired),
                            AudioEventKind::LoadedMetadata => engine.on_loaded_metadata(&fired),
                        }
                    }
                }));
                let _ = audio.add_event_listener_with_callback(event_name, closure.as_ref().unchecked_ref());
                self.state.borrow_mut().dom_closures.push(closure);
            }
        }
    }

    fn start_tick_interval(&self) {
        let weak: Weak<RefCell<EngineState>> = Rc::downgrade(&self.state);
        let service = self.service.clone();
        let interval = Interval::new(TICK_MS, move || {
            if let Some(engine) = Self::upgrade(&weak, &service) {
                engine.on_tick();
            }
        });
        self.state.borrow_mut().tick_interval = Some(interval);
    }

    /// Publishes the current track metadata and the playback state
    /// to the browser media session, so lock screens and hardware
    /// keys follow the player. Browsers without a media session
    /// simply skip this.
    fn update_media_session(&self) {
        let Some(session) = media_session() else { return };
        let snapshot = self.snapshot();
        let Some(track) = snapshot.current_track.clone() else { return };
        if let Some(metadata) = media_metadata_for(&track) {
            let _ = js_sys::Reflect::set(&session, &JsValue::from("metadata"), &metadata);
        }
        let state_name = if snapshot.playing { "playing" } else { "paused" };
        let _ = js_sys::Reflect::set(&session, &JsValue::from("playbackState"), &JsValue::from(state_name));
    }

    fn register_media_session_handlers(&self) {
        let Some(session) = media_session() else { return };
        let Ok(handler) = js_sys::Reflect::get(&session, &JsValue::from("setActionHandler")) else { return };
        let Ok(handler) = handler.dyn_into::<js_sys::Function>() else { return };
        for (name, action) in [
            ("play", MediaAction::Play),
            ("pause", MediaAction::Pause),
            ("previoustrack", MediaAction::Previous),
            ("nexttrack", MediaAction::Next),
            ("seekto", MediaAction::SeekTo),
        ] {
            let weak: Weak<RefCell<EngineState>> = Rc::downgrade(&self.state);
            let service = self.service.clone();
            let closure = Closure::<dyn FnMut(JsValue)>::wrap(Box::new(move |details: JsValue| {
                if let Some(engine) = Self::upgrade(&weak, &service) {
                    match action {
                        MediaAction::Play => engine.play(),
                        MediaAction::Pause => engine.pause(),
                        MediaAction::Previous => engine.previous(),
                        MediaAction::Next => engine.next(),
                        MediaAction::SeekTo => {
                            if let Ok(seek) = js_sys::Reflect::get(&details, &JsValue::from("seekTime")) {
                                if let Some(seek) = seek.as_f64() {
                                    engine.seek_to(seek);
                                }
                            }
                        }
                    }
                }
            }));
            let callback: js_sys::Function = closure.as_ref().unchecked_ref::<js_sys::Function>().clone();
            let _ = handler.call2(&session, &JsValue::from(name), &JsValue::from(callback));
            self.state.borrow_mut().media_closures.push(closure);
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MediaAction {
    Play,
    Pause,
    Previous,
    Next,
    SeekTo,
}

fn create_audio_element() -> Option<HtmlAudioElement> { HtmlAudioElement::new().ok() }

fn apply_volume(audio: Option<&HtmlAudioElement>, volume: f64, muted: bool) {
    if let Some(audio) = audio {
        audio.set_volume(clamp_volume(if muted { 0.0 } else { volume }));
        audio.set_muted(muted);
    }
}

fn is_current_audio(state: &EngineState, fired: &HtmlAudioElement) -> bool {
    state.current_audio.as_ref().is_some_and(|audio| JsValue::from(audio.clone()) == JsValue::from(fired.clone()))
}

/// The browser media session object when the browser offers one.
/// The typed web-sys binding sits behind an unstable flag, so the
/// player reads the object dynamically instead.
fn media_session() -> Option<JsValue> {
    let window = window()?;
    let navigator: js_sys::Object = window.navigator().unchecked_into();
    let session = js_sys::Reflect::get(&navigator, &JsValue::from("mediaSession")).ok()?;
    if session.is_undefined() || session.is_null() {
        None
    } else {
        Some(session)
    }
}

fn media_metadata_for(track: &MusicTrackDto) -> Option<JsValue> {
    let window = window()?;
    let window_object: js_sys::Object = window.unchecked_into();
    let constructor = js_sys::Reflect::get(&window_object, &JsValue::from("MediaMetadata")).ok()?;
    let constructor = constructor.dyn_into::<js_sys::Function>().ok()?;
    let init = js_sys::Object::new();
    let _ = js_sys::Reflect::set(&init, &JsValue::from("title"), &JsValue::from(&track.title));
    let _ = js_sys::Reflect::set(
        &init,
        &JsValue::from("artist"),
        &JsValue::from(track.artist.as_deref().unwrap_or_default()),
    );
    let _ = js_sys::Reflect::set(
        &init,
        &JsValue::from("album"),
        &JsValue::from(track.album.as_deref().unwrap_or_default()),
    );
    if let Some(cover_url) = track.cover_url.as_deref() {
        let artwork = js_sys::Array::new();
        let image = js_sys::Object::new();
        let _ =
            js_sys::Reflect::set(&image, &JsValue::from("src"), &JsValue::from(cover_url_with_size(cover_url, 600)));
        let _ = js_sys::Reflect::set(&image, &JsValue::from("sizes"), &JsValue::from("600x600"));
        artwork.push(&image);
        let _ = js_sys::Reflect::set(&init, &JsValue::from("artwork"), &JsValue::from(artwork));
    }
    let arguments = js_sys::Array::new();
    arguments.push(&init);
    js_sys::Reflect::construct(&constructor, &arguments).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn seek_targets_clamp_to_the_track_or_floor_at_zero() {
        assert_eq!(clamp_seek_target(-5.0, 100.0), 0.0);
        assert_eq!(clamp_seek_target(50.0, 100.0), 50.0);
        assert_eq!(clamp_seek_target(150.0, 100.0), 100.0);
        assert_eq!(clamp_seek_target(-5.0, 0.0), 0.0);
        assert_eq!(clamp_seek_target(50.0, 0.0), 50.0);
    }

    #[test]
    fn volume_clamps_to_the_audio_range() {
        assert_eq!(clamp_volume(-0.5), 0.0);
        assert_eq!(clamp_volume(0.0), 0.0);
        assert_eq!(clamp_volume(0.42), 0.42);
        assert_eq!(clamp_volume(1.5), 1.0);
        assert_eq!(clamp_volume(f64::NAN), 1.0);
        assert_eq!(clamp_volume(f64::INFINITY), 1.0);
    }

    #[test]
    fn snapshot_seek_text_uses_position_and_effective_duration() {
        let snapshot = PlayerSnapshot {
            queue: Vec::new(),
            current_index: None,
            current_track: None,
            playing: false,
            position_secs: 65.0,
            duration_secs: 0.0,
            volume: 1.0,
            muted: false,
            shuffle: false,
        };
        assert_eq!(snapshot.effective_duration_secs(), 0.0);
        assert_eq!(snapshot.seek_aria_value_text(), "1:05 / 0:00");

        let playing = PlayerSnapshot { position_secs: 5.0, duration_secs: 125.0, playing: true, ..snapshot };
        assert_eq!(playing.effective_duration_secs(), 125.0);
        assert_eq!(playing.seek_aria_value_text(), "0:05 / 2:05");
    }
}
