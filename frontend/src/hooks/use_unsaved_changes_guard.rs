use std::cell::Cell;
use wasm_bindgen::{closure::Closure, JsCast};
use web_sys::BeforeUnloadEvent;
use yew::prelude::*;

thread_local! {
    static DIRTY_EDITORS: Cell<usize> = const { Cell::new(0) };
}

/// Whether any part of the page has changes that a reload would lose.
pub fn has_unsaved_changes() -> bool { DIRTY_EDITORS.get() > 0 }

/// Asks the browser for confirmation before it unloads the page (refresh, close, navigation) while `dirty`.
#[hook]
pub fn use_unsaved_changes_guard(dirty: bool) {
    use_effect_with(dirty, move |&dirty| {
        if dirty {
            DIRTY_EDITORS.set(DIRTY_EDITORS.get() + 1);
        }
        let listener = dirty
            .then(|| {
                let window = web_sys::window()?;
                let closure =
                    Closure::<dyn FnMut(BeforeUnloadEvent)>::wrap(Box::new(move |event: BeforeUnloadEvent| {
                        event.prevent_default();
                        event.set_return_value("");
                    }));
                window.add_event_listener_with_callback("beforeunload", closure.as_ref().unchecked_ref()).ok()?;
                Some((window, closure))
            })
            .flatten();
        move || {
            if dirty {
                DIRTY_EDITORS.set(DIRTY_EDITORS.get().saturating_sub(1));
            }
            if let Some((window, closure)) = listener {
                let _ = window.remove_event_listener_with_callback("beforeunload", closure.as_ref().unchecked_ref());
            }
        }
    });
}
