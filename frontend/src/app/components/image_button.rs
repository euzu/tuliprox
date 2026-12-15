use crate::app::components::button_utils::prevent_default_and_stop;
use web_sys::MouseEvent;
use yew::prelude::*;

/// A borderless button around arbitrary content: a cover image in
/// the player bar or a text label in a tab list. The caller class
/// carries the layout; the shared class only resets the native
/// button look and draws the focus ring.
#[derive(Properties, Clone, PartialEq, Debug)]
pub struct ImageButtonProps {
    pub onclick: Callback<MouseEvent>,
    #[prop_or_default]
    pub class: String,
    #[prop_or_default]
    pub aria_label: Option<String>,
    #[prop_or_default]
    pub title: Option<String>,
    /// ARIA role override, for example `tab` in a tab list.
    #[prop_or_default]
    pub role: Option<String>,
    #[prop_or_default]
    pub aria_selected: Option<bool>,
    #[prop_or_default]
    pub aria_controls: Option<String>,
    pub children: Children,
}

#[component]
pub fn ImageButton(props: &ImageButtonProps) -> Html {
    let handle_click = {
        let click = props.onclick.clone();
        prevent_default_and_stop::<(), _>(move |event: MouseEvent| click.emit(event))
    };
    image_button_view(props, handle_click)
}

fn image_button_view(props: &ImageButtonProps, handle_click: Callback<MouseEvent>) -> Html {
    html! {
        <button
            type="button"
            class={classes!("tp__image-button", props.class.clone())}
            aria-label={props.aria_label.clone()}
            title={props.title.clone()}
            role={props.role.clone()}
            aria-selected={props.aria_selected.map(|selected| selected.to_string())}
            aria-controls={props.aria_controls.clone()}
            onclick={handle_click}
        >
            { for props.children.iter() }
        </button>
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    fn cover_props() -> ImageButtonProps {
        ImageButtonProps {
            onclick: Callback::noop(),
            class: "tp__music-player-bar__cover-button".to_string(),
            aria_label: Some("Open now playing".to_string()),
            title: Some("Open now playing".to_string()),
            role: None,
            aria_selected: None,
            aria_controls: None,
            children: Children::new(vec![html! { <img src="cover.jpg" alt="" /> }]),
        }
    }

    fn tab_props(selected: bool) -> ImageButtonProps {
        ImageButtonProps {
            onclick: Callback::noop(),
            class: "tp__music-now-playing__tab".to_string(),
            aria_label: None,
            title: None,
            role: Some("tab".to_string()),
            aria_selected: Some(selected),
            aria_controls: Some("music-now-playing-panel-LABEL.MUSIC_LYRICS".to_string()),
            children: Children::new(vec![html! { "Lyrics" }]),
        }
    }

    #[test]
    fn image_button_renders_cover_button_attributes() {
        let Html::VTag(button) = image_button_view(&cover_props(), Callback::noop()) else {
            panic!("ImageButton must render a native button");
        };
        let attributes = button.attributes.iter().collect::<HashMap<_, _>>();

        assert_eq!(button.tag(), "button");
        assert_eq!(attributes.get("type"), Some(&"button"));
        assert_eq!(attributes.get("class"), Some(&"tp__image-button tp__music-player-bar__cover-button"));
        assert_eq!(attributes.get("aria-label"), Some(&"Open now playing"));
        assert_eq!(attributes.get("title"), Some(&"Open now playing"));
        assert_eq!(attributes.get("role"), None);
        assert_eq!(attributes.get("aria-selected"), None);
        assert_eq!(attributes.get("aria-controls"), None);
    }

    #[test]
    fn image_button_renders_tab_button_attributes() {
        for (selected, expected) in [(true, "true"), (false, "false")] {
            let Html::VTag(button) = image_button_view(&tab_props(selected), Callback::noop()) else {
                panic!("ImageButton must render a native button");
            };
            let attributes = button.attributes.iter().collect::<HashMap<_, _>>();

            assert_eq!(button.tag(), "button");
            assert_eq!(attributes.get("type"), Some(&"button"));
            assert_eq!(attributes.get("class"), Some(&"tp__image-button tp__music-now-playing__tab"));
            assert_eq!(attributes.get("role"), Some(&"tab"));
            assert_eq!(attributes.get("aria-selected"), Some(&expected));
            assert_eq!(attributes.get("aria-controls"), Some(&"music-now-playing-panel-LABEL.MUSIC_LYRICS"));
            assert_eq!(attributes.get("aria-label"), None);
            assert_eq!(attributes.get("title"), None);
        }
    }

    #[test]
    fn image_button_styles_use_theme_focus_token() {
        let styles = include_str!("../../../scss/app/components/_image_button.scss");

        assert!(styles.contains("outline: 2px solid var(--theme-palette-border-focus);"));
        assert!(styles.contains("background: none;"));
        assert!(styles.contains(".tp__image-button {"));
    }
}
