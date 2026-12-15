use super::{
    engine::MusicPlayerEngine,
    queue::{player_key_action, PlayerKeyAction},
};
use crate::hooks::{is_text_input_focused, use_key_down, use_service_context};
use std::rc::Rc;
use yew::prelude::*;

/// The player engine as context value. Identity is the wrapped
/// engine, so the context stays equal across renders.
#[derive(Clone)]
pub struct MusicPlayerContext {
    engine: Rc<MusicPlayerEngine>,
}

impl MusicPlayerContext {
    pub fn engine(&self) -> Rc<MusicPlayerEngine> { self.engine.clone() }
}

impl PartialEq for MusicPlayerContext {
    fn eq(&self, other: &Self) -> bool { Rc::ptr_eq(&self.engine, &other.engine) }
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
    let context = use_memo((), |()| MusicPlayerContext { engine: (*engine).clone() });

    {
        let restore_engine = (*engine).clone();
        use_effect_with((), move |()| {
            restore_engine.restore();
        });
    }

    {
        let key_engine = (*engine).clone();
        use_key_down((), move |event: &KeyboardEvent| {
            if is_text_input_focused(event) {
                return;
            }
            let Some(action) = player_key_action(&event.key(), event.shift_key()) else { return };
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
        <ContextProvider<MusicPlayerContext> context={(*context).clone()}>
            { for props.children.iter() }
        </ContextProvider<MusicPlayerContext>>
    }
}

/// The shared player engine of the surrounding music provider.
#[hook]
pub fn use_music_player() -> Rc<MusicPlayerEngine> {
    use_context::<MusicPlayerContext>().expect("Music player provider not found").engine()
}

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
