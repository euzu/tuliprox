use super::{
    engine::MusicPlayerEngine,
    queue::{player_key_action_with_modifiers, PlayerKeyAction},
};
use crate::hooks::{is_interactive_target, use_key_down, use_service_context};
use std::{cell::RefCell, rc::Rc};
use yew::prelude::*;

/// Navigation of the music tab, registered by the tab so the
/// player bar and the now playing view can open detail pages.
#[derive(Clone)]
pub struct MusicNavCallbacks {
    pub open_album: Callback<(String, String)>,
    pub open_artist: Callback<(String, String)>,
}

/// The player engine as context value, plus the now playing
/// visibility shared between the bar and the music tab. Identity
/// is the wrapped engine and the open flag, so consumers only
/// re-render when the panel opens or closes.
#[derive(Clone)]
pub struct MusicPlayerContext {
    engine: Rc<MusicPlayerEngine>,
    now_playing_open: bool,
    set_now_playing_open: Callback<bool>,
    nav: Rc<RefCell<Option<MusicNavCallbacks>>>,
}

impl MusicPlayerContext {
    pub fn engine(&self) -> Rc<MusicPlayerEngine> { self.engine.clone() }

    pub fn now_playing_open(&self) -> bool { self.now_playing_open }

    pub fn set_now_playing_open(&self, open: bool) { self.set_now_playing_open.emit(open); }

    /// Registers the navigation callbacks of the music tab.
    pub fn register_nav(&self, callbacks: MusicNavCallbacks) { *self.nav.borrow_mut() = Some(callbacks); }

    /// Drops the registered navigation callbacks on unmount.
    pub fn clear_nav(&self) { *self.nav.borrow_mut() = None; }

    pub fn nav_callbacks(&self) -> Option<MusicNavCallbacks> { self.nav.borrow().clone() }
}

impl PartialEq for MusicPlayerContext {
    fn eq(&self, other: &Self) -> bool {
        Rc::ptr_eq(&self.engine, &other.engine) && self.now_playing_open == other.now_playing_open
    }
}

impl Eq for MusicPlayerContext {}

#[derive(Properties, Clone, PartialEq)]
pub struct MusicPlayerProviderProps {
    #[prop_or_default]
    pub children: Children,
}

/// Owns the one player engine of the music tab and puts it above
/// the tab switch, so playback continues while the user moves
/// between the playlist and the music view. The engine restores
/// the saved queue on mount and listens for the player shortcuts
/// outside text inputs.
#[component]
pub fn MusicPlayerProvider(props: &MusicPlayerProviderProps) -> Html {
    let services = use_service_context();
    let engine = use_state(|| Rc::new(MusicPlayerEngine::new(Rc::clone(&services.music))));
    let now_playing_open = use_state(|| false);
    let nav = use_state(|| Rc::new(RefCell::new(None::<MusicNavCallbacks>)));
    let set_now_playing_open = {
        let now_playing_open = now_playing_open.clone();
        Callback::from(move |open: bool| now_playing_open.set(open))
    };
    let context = MusicPlayerContext {
        engine: (*engine).clone(),
        now_playing_open: *now_playing_open,
        set_now_playing_open,
        nav: (*nav).clone(),
    };

    {
        let restore_engine = (*engine).clone();
        use_effect_with((), move |()| {
            restore_engine.restore();
            let cleanup_engine = restore_engine.clone();
            // Unmount (logout, user switch) tears the engine
            // down: audio stops and late completions go inert.
            move || cleanup_engine.dispose()
        });
    }

    {
        let key_engine = (*engine).clone();
        use_key_down((), move |event: &KeyboardEvent| {
            if is_interactive_target(event) {
                return;
            }
            let has_track = key_engine.snapshot().current_track.is_some();
            let Some(action) = player_key_action_with_modifiers(
                &event.key(),
                event.shift_key(),
                event.alt_key(),
                event.ctrl_key(),
                event.meta_key(),
                has_track,
            ) else {
                return;
            };
            event.prevent_default();
            match action {
                PlayerKeyAction::TogglePlay => key_engine.toggle_play_pause(),
                PlayerKeyAction::PreviousTrack => key_engine.previous(),
                PlayerKeyAction::NextTrack => key_engine.next(),
                PlayerKeyAction::SeekBySecs(secs) => key_engine.seek_by(f64::from(secs)),
                PlayerKeyAction::ToggleMute => key_engine.toggle_mute(),
            }
        });
    }

    html! {
        <ContextProvider<MusicPlayerContext> context={context}>
            { for props.children.iter() }
        </ContextProvider<MusicPlayerContext>>
    }
}

/// The shared player context of the surrounding music provider.
#[hook]
pub fn use_music_player_context() -> MusicPlayerContext {
    use_context::<MusicPlayerContext>().expect("Music player provider not found")
}

/// The shared player engine of the surrounding music provider.
#[hook]
pub fn use_music_player() -> Rc<MusicPlayerEngine> { use_music_player_context().engine() }

/// Re-render counter that rises on every engine event. Components
/// read a fresh snapshot after the counter changes and the
/// subscription ends with the component.
#[hook]
pub fn use_player_events(engine: Rc<MusicPlayerEngine>) -> UseStateHandle<i64> {
    let version = use_state(|| 0i64);
    {
        let subscribed = engine.clone();
        let counter = version.clone();
        use_effect_with((), move |()| {
            let id = subscribed.subscribe(Callback::from(move |_| counter.set(*counter + 1)));
            let cleanup_engine = subscribed.clone();
            move || cleanup_engine.unsubscribe(id)
        });
    }
    version
}
