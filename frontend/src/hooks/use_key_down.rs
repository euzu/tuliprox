use wasm_bindgen::{prelude::Closure, JsCast};
use web_sys::{window, HtmlElement, KeyboardEvent};
use yew::prelude::*;

/// Returns `true` when the event originates from a control where typing should
/// take precedence over global shortcuts (text inputs, textareas, selects or
/// content-editable elements). Global handlers that would otherwise swallow a
/// key (e.g. Delete) should bail out early when this is `true`.
pub fn is_text_input_focused(event: &KeyboardEvent) -> bool {
    let Some(element) = event.target().and_then(|t| t.dyn_into::<HtmlElement>().ok()) else {
        return false;
    };
    let tag = element.tag_name().to_lowercase();
    matches!(tag.as_str(), "input" | "textarea" | "select") || element.is_content_editable()
}

/// Whether a target with this tag, role, and editable state owns
/// its keyboard handling. Interactive targets (buttons, links,
/// form controls, widget roles) activate on Space and Enter
/// natively, so a global shortcut must leave those presses alone.
pub fn target_blocks_shortcuts(tag: &str, role: Option<&str>, content_editable: bool) -> bool {
    if content_editable {
        return true;
    }
    let tag = tag.to_lowercase();
    if matches!(tag.as_str(), "button" | "input" | "textarea" | "select" | "a" | "summary") {
        return true;
    }
    matches!(
        role,
        Some(
            "button"
                | "link"
                | "tab"
                | "menuitem"
                | "menuitemcheckbox"
                | "menuitemradio"
                | "option"
                | "switch"
                | "checkbox"
                | "radio"
                | "slider"
                | "spinbutton"
                | "combobox"
                | "textbox"
                | "searchbox"
        )
    )
}

/// Returns `true` when a window-level shortcut must not claim this
/// key press: another handler already handled it, or the press
/// started on an interactive target that handles keys itself.
pub fn is_interactive_target(event: &KeyboardEvent) -> bool {
    if event.default_prevented() {
        return true;
    }
    let Some(element) = event.target().and_then(|t| t.dyn_into::<HtmlElement>().ok()) else {
        return false;
    };
    target_blocks_shortcuts(
        &element.tag_name(),
        element.get_attribute("role").as_deref(),
        element.is_content_editable(),
    )
}

/// Registers a window-level `keydown` listener for the lifetime of the component
/// and re-registers it whenever `deps` change. The listener is removed on
/// cleanup, so callers never have to manage `add`/`remove_event_listener`
/// boilerplate themselves.
#[hook]
pub fn use_key_down<D, F>(deps: D, handler: F)
where
    D: PartialEq + 'static,
    F: Fn(&KeyboardEvent) + 'static,
{
    use_effect_with(deps, move |_| {
        let closure = Closure::<dyn FnMut(KeyboardEvent)>::wrap(Box::new(move |event: KeyboardEvent| {
            handler(&event);
        }));

        if let Some(win) = window() {
            let _ = win.add_event_listener_with_callback("keydown", closure.as_ref().unchecked_ref());
        }

        move || {
            if let Some(win) = window() {
                let _ = win.remove_event_listener_with_callback("keydown", closure.as_ref().unchecked_ref());
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn interactive_tags_and_roles_block_global_shortcuts() {
        for tag in ["button", "BUTTON", "input", "textarea", "select", "a", "summary"] {
            assert!(target_blocks_shortcuts(tag, None, false), "{tag} keeps its native key handling");
        }
        for role in [
            "button",
            "link",
            "tab",
            "menuitem",
            "menuitemcheckbox",
            "menuitemradio",
            "option",
            "switch",
            "checkbox",
            "radio",
            "slider",
            "spinbutton",
            "combobox",
            "textbox",
            "searchbox",
        ] {
            assert!(target_blocks_shortcuts("div", Some(role), false), "role {role} keeps its native key handling");
        }
        assert!(target_blocks_shortcuts("div", None, true), "content-editable keeps its native key handling");

        for tag in ["div", "span", "li", "section", "td"] {
            assert!(!target_blocks_shortcuts(tag, None, false), "plain {tag} content keeps the shortcuts");
        }
        assert!(!target_blocks_shortcuts("div", Some("tabpanel"), false));
        assert!(!target_blocks_shortcuts("div", Some("region"), false));
    }
}
