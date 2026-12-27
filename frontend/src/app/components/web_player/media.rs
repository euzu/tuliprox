use super::progress::PlaybackSample;
use serde::Deserialize;
use shared::model::{WebPlayerClientDto, WebPlayerErrorDto, WebPlayerRefusalDto};
use wasm_bindgen::prelude::*;
use web_sys::{Element, EventTarget};

type Callback = Closure<dyn FnMut(JsValue)>;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VideoEventKind {
    Metadata,
    Pause,
    Seeking,
    Ended,
    Play,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
pub struct VideoProgressPayload {
    pub kind: VideoEventKind,
    pub position: u32,
    pub duration: Option<u32>,
    pub playing: bool,
    pub ended: bool,
}

impl VideoProgressPayload {
    pub const fn sample(self) -> PlaybackSample {
        PlaybackSample { position_secs: self.position, duration_secs: self.duration, ended: self.ended }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
pub struct VideoSnapshot {
    pub position: u32,
    pub duration: Option<u32>,
    pub playing: bool,
    pub ended: bool,
}

impl VideoSnapshot {
    pub const fn sample(self) -> PlaybackSample {
        PlaybackSample { position_secs: self.position, duration_secs: self.duration, ended: self.ended }
    }
}

/// One sound or subtitle track of the title that plays.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
pub struct VideoTrack {
    pub id: String,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub language: String,
    #[serde(default)]
    pub selected: bool,
    #[serde(rename = "default", default)]
    pub is_default: bool,
    #[serde(default)]
    pub forced: bool,
}

/// The sound and subtitle tracks of the title that plays, as reported by `observeTracks`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
pub struct VideoTracksPayload {
    #[serde(default)]
    pub audio: Vec<VideoTrack>,
    #[serde(default)]
    pub subtitles: Vec<VideoTrack>,
}

#[wasm_bindgen(module = "/src/app/components/web_player/media.js")]
extern "C" {
    type Handle;
    #[wasm_bindgen(method)]
    fn detach(this: &Handle);

    type ProgressHandle;
    #[wasm_bindgen(method)]
    fn detach(this: &ProgressHandle);
    #[wasm_bindgen(method)]
    fn snapshot(this: &ProgressHandle) -> String;

    type TracksHandle;
    #[wasm_bindgen(method)]
    fn detach(this: &TracksHandle);
    #[wasm_bindgen(method, js_name = chooseAudio)]
    fn choose_audio(this: &TracksHandle, id: &str);
    #[wasm_bindgen(method, js_name = chooseSubtitle)]
    fn choose_subtitle(this: &TracksHandle, id: Option<&str>);

    fn capabilities() -> String;
    fn attach(
        video: &Element,
        url: &str,
        is_hls: bool,
        library: &str,
        begin_at: u32,
        is_live: bool,
        on_failure: &Callback,
    ) -> Handle;
    #[wasm_bindgen(js_name = onLeave)]
    fn on_leave(callback: &Callback) -> Handle;
    #[wasm_bindgen(js_name = onReturn)]
    fn on_return(callback: &Callback) -> Handle;
    #[wasm_bindgen(js_name = stopOnLeave)]
    pub fn stop_on_leave(url: &str, token: Option<String>);
    #[wasm_bindgen(js_name = seekTo)]
    pub fn seek_to(video: &Element, seconds: f64);
    /// Jumps when `seconds` is loaded already.
    #[wasm_bindgen(js_name = seekLoaded)]
    pub fn seek_loaded(video: &Element, seconds: f64) -> bool;
    pub fn position(video: &Element) -> u32;
    #[wasm_bindgen(js_name = togglePlay)]
    pub fn toggle_play(video: &Element);
    #[wasm_bindgen(js_name = toggleMute)]
    pub fn toggle_mute(video: &Element);
    /// Whether the page can set the loudness of a video element at all.
    #[wasm_bindgen(js_name = volumeSettable)]
    pub fn volume_settable() -> bool;
    /// Sets the loudness in percent; 0 mutes.
    #[wasm_bindgen(js_name = setLoudness)]
    pub fn set_loudness(video: &Element, percent: u8);
    #[wasm_bindgen(js_name = observeLoudness)]
    fn observe_loudness(video: &Element, on_change: &Callback) -> Handle;
    #[wasm_bindgen(js_name = seekBy)]
    pub fn seek_by(video: &Element, delta_seconds: f64);
    #[wasm_bindgen(js_name = toggleFullscreen)]
    pub fn toggle_fullscreen(element: &Element);
    #[wasm_bindgen(js_name = isFullscreen)]
    pub fn is_fullscreen() -> bool;
    #[wasm_bindgen(js_name = isVideoFullscreen)]
    pub fn fullscreen_is_video() -> bool;
    #[wasm_bindgen(js_name = wasClicked)]
    pub fn was_clicked(target: Option<EventTarget>) -> bool;
    #[wasm_bindgen(js_name = hasVisibleFocus)]
    pub fn has_visible_focus(target: Option<EventTarget>) -> bool;
    #[wasm_bindgen(js_name = popupMenuOpen)]
    pub fn popup_menu_open() -> bool;
    #[wasm_bindgen(js_name = togglePictureInPicture)]
    pub fn toggle_picture_in_picture(video: &Element);
    #[wasm_bindgen(js_name = pictureInPictureEnabled)]
    pub fn picture_in_picture_enabled() -> bool;
    #[wasm_bindgen(js_name = dialogOpen)]
    pub fn dialog_open() -> bool;
    #[wasm_bindgen(js_name = scrollChannelIntoView)]
    pub fn scroll_channel_into_view(virtual_id: u32);
    #[wasm_bindgen(js_name = saveProgressOnLeave)]
    pub fn save_progress_on_leave(url: &str, token: Option<String>, body_json: &str);
    #[wasm_bindgen(js_name = observeProgress)]
    fn observe_progress(video: &Element, on_event: &Callback) -> ProgressHandle;
    #[wasm_bindgen(js_name = observeTracks)]
    fn observe_tracks(video: &Element, on_change: &Callback) -> TracksHandle;
    #[wasm_bindgen(js_name = languageName)]
    fn language_name_js(code: &str, locale: &str) -> String;
}

/// What this browser plays.
pub fn client() -> WebPlayerClientDto { serde_json::from_str(&capabilities()).unwrap_or_default() }

/// A JavaScript object together with the callback it calls; dropping it ends both.
pub struct Attached {
    handle: Handle,
    _callback: Callback,
}

/// Why a title ended early.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TitleFailure {
    /// The browser cannot show the picture or play the sound.
    Undecodable,
    /// The source or the server gave up, with the error of the server if there is one.
    Ended(Option<WebPlayerErrorDto>),
}

impl TitleFailure {
    fn parse(answer: Option<&str>) -> Self {
        match answer {
            Some("undecodable") => Self::Undecodable,
            answer => Self::Ended(answer.and_then(|text| serde_json::from_str(text).ok())),
        }
    }

    /// Whether the format is the reason, so another source of the same channel can play. The server finds some formats
    /// only when it opens the stream.
    pub const fn is_about_format(&self) -> bool {
        match self {
            Self::Undecodable => true,
            Self::Ended(Some(answer)) => matches!(
                answer.error,
                WebPlayerRefusalDto::UnsupportedContainer
                    | WebPlayerRefusalDto::UnsupportedVideo
                    | WebPlayerRefusalDto::UnsupportedAudio
            ),
            Self::Ended(None) => false,
        }
    }

    /// Whether the source failed or ended, with no format reason.
    pub const fn is_source_failure(&self) -> bool {
        match self {
            Self::Ended(Some(answer)) => matches!(answer.error, WebPlayerRefusalDto::SourceFailed),
            Self::Ended(None) => true,
            Self::Undecodable => false,
        }
    }
}

impl Attached {
    pub fn title(
        video: &Element,
        url: &str,
        is_hls: bool,
        library: &str,
        begin_at: u32,
        is_live: bool,
        mut on_failure: impl FnMut(TitleFailure) + 'static,
    ) -> Self {
        let callback = Callback::new(move |answer: JsValue| {
            on_failure(TitleFailure::parse(answer.as_string().as_deref()));
        });
        Self { handle: attach(video, url, is_hls, library, begin_at, is_live, &callback), _callback: callback }
    }

    /// Tells the loudness of `video` in percent, now and on every change; 0 while muted.
    pub fn loudness(video: &Element, mut on_change: impl FnMut(u8) + 'static) -> Self {
        let callback = Callback::new(move |percent: JsValue| {
            #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
            on_change(percent.as_f64().unwrap_or_default().clamp(0.0, 100.0) as u8);
        });
        Self { handle: observe_loudness(video, &callback), _callback: callback }
    }

    pub fn page_leave(mut on_leave_page: impl FnMut() + 'static) -> Self {
        let callback = Callback::new(move |_| on_leave_page());
        Self { handle: on_leave(&callback), _callback: callback }
    }

    /// Calls back when the page comes back from the back/forward cache.
    pub fn page_return(mut on_return_page: impl FnMut() + 'static) -> Self {
        let callback = Callback::new(move |_| on_return_page());
        Self { handle: on_return(&callback), _callback: callback }
    }
}

impl Drop for Attached {
    fn drop(&mut self) { self.handle.detach(); }
}

/// Attached `<video>` progress observer; dropping it calls `detach()` to remove every listener.
pub struct AttachedProgress {
    handle: ProgressHandle,
    _callback: Callback,
}

impl AttachedProgress {
    pub fn attach(video: &Element, mut on_event: impl FnMut(VideoProgressPayload) + 'static) -> Self {
        let callback = Callback::new(move |raw: JsValue| {
            if let Some(payload) = raw.as_string().and_then(|text| serde_json::from_str(&text).ok()) {
                on_event(payload);
            }
        });
        Self { handle: observe_progress(video, &callback), _callback: callback }
    }

    pub fn snapshot(&self) -> Option<VideoSnapshot> { serde_json::from_str(&self.handle.snapshot()).ok() }
}

impl Drop for AttachedProgress {
    fn drop(&mut self) { self.handle.detach(); }
}

/// The name of `code` in `locale`, or `None` when the browser does not know the code.
pub fn language_name(code: &str, locale: &str) -> Option<String> {
    if code.trim().is_empty() {
        return None;
    }
    let name = language_name_js(code, locale);
    (!name.trim().is_empty()).then_some(name)
}

/// Attached track observer of a `<video>` element; dropping it calls `detach()` and removes every listener.
pub struct AttachedTracks {
    handle: TracksHandle,
    _callback: Callback,
}

impl AttachedTracks {
    pub fn attach(video: &Element, mut on_change: impl FnMut(VideoTracksPayload) + 'static) -> Self {
        let callback = Callback::new(move |raw: JsValue| {
            if let Some(payload) = raw.as_string().and_then(|text| serde_json::from_str(&text).ok()) {
                on_change(payload);
            }
        });
        Self { handle: observe_tracks(video, &callback), _callback: callback }
    }

    pub fn choose_audio(&self, id: &str) { self.handle.choose_audio(id); }

    /// `None` turns the subtitles off.
    pub fn choose_subtitle(&self, id: Option<&str>) { self.handle.choose_subtitle(id); }
}

impl Drop for AttachedTracks {
    fn drop(&mut self) { self.handle.detach(); }
}
