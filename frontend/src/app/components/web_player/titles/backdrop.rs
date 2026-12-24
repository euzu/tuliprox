use super::model::{BackdropImage, BackdropKind};
use yew::prelude::*;

#[derive(Properties, Clone, PartialEq)]
pub struct BackdropStageProps {
    pub image: Option<BackdropImage>,
    #[prop_or_default]
    pub fallback_poster: Option<String>,
    #[prop_or_default]
    pub detail_mode: bool,
}

/// Renders two stacked backdrop layers that cross-fade with opacity only over a theme-aware scrim.
#[component]
pub fn BackdropStage(props: &BackdropStageProps) -> Html {
    let layers = use_state(|| [None::<BackdropImage>, None::<BackdropImage>]);
    let active_idx = use_state(|| 0usize);

    {
        let layers = layers.clone();
        let active_idx = active_idx.clone();
        let target = props.image.clone();
        use_effect_with(target, move |target| {
            let current_idx = *active_idx;
            if layers[current_idx] != *target {
                let next_idx = 1 - current_idx;
                let mut next_layers = (*layers).clone();
                next_layers[next_idx] = target.clone();
                layers.set(next_layers);
                active_idx.set(next_idx);
            }
            || ()
        });
    }

    let render_layer = |idx: usize| -> Html {
        let is_active = *active_idx == idx;
        let layer_image = layers[idx].as_ref();
        let is_blurred = layer_image.is_some_and(|img| img.kind == BackdropKind::BlurredPoster);
        let on_error = {
            let layers = layers.clone();
            let fallback_poster = props.fallback_poster.clone();
            Callback::from(move |_: Event| {
                let mut next_layers = (*layers).clone();
                let replacement = match (&next_layers[idx], fallback_poster.as_deref()) {
                    (Some(current), Some(poster))
                        if current.kind == BackdropKind::Backdrop
                            && !poster.trim().is_empty()
                            && poster.trim() != current.url =>
                    {
                        Some(BackdropImage { url: poster.trim().to_string(), kind: BackdropKind::BlurredPoster })
                    }
                    _ => None,
                };
                if next_layers[idx] != replacement {
                    next_layers[idx] = replacement;
                    layers.set(next_layers);
                }
            })
        };

        html! {
            <div
                key={idx}
                class={classes!(
                    "tp__web-titles__backdrop-layer",
                    is_active.then_some("tp__web-titles__backdrop-layer--active"),
                    is_blurred.then_some("tp__web-titles__backdrop-layer--blurred")
                )}
            >
                if let Some(img) = layer_image {
                    <img
                        src={img.url.clone()}
                        alt=""
                        decoding="async"
                        onerror={on_error}
                    />
                }
            </div>
        }
    };

    html! {
        <div class="tp__web-titles__backdrop" aria-hidden="true">
            { render_layer(0) }
            { render_layer(1) }
            <div class={classes!("tp__web-titles__scrim", props.detail_mode.then_some("tp__web-titles__scrim--detail"))} />
        </div>
    }
}
