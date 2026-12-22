use crate::{hooks::use_service_context, i18n::use_translation, utils::t_safe};
use futures::future::abortable;
use wasm_bindgen_futures::spawn_local;
use yew::{classes, component, hook, html, use_effect_with, use_force_update, AttrValue, Html, Properties};

pub fn display_country_code(code: Option<&str>) -> Option<String> {
    let normalized = code?.trim().to_ascii_uppercase();
    let is_iso_country = normalized.len() == 2 && normalized.as_bytes().iter().all(u8::is_ascii_alphabetic);
    if is_iso_country {
        Some(normalized)
    } else {
        None
    }
}

#[derive(Properties, Clone, PartialEq)]
pub struct CountryProps {
    pub country_code: Option<String>,
    #[prop_or_default]
    pub classes: Option<String>,
}

/// Renders the component again once the flags are loaded. They often arrive after the first streams of a page load,
/// and a component with unchanged properties is not rendered again by its parent. The wait ends with the component:
/// without `GeoIP` the flags are never loaded.
#[hook]
fn use_loaded_flags(has_country: bool) {
    let flags = use_service_context().flags.clone();
    let update = use_force_update();
    // Taken while rendering: the flags can arrive before the effect runs.
    let waiting = has_country && !flags.is_loaded();
    use_effect_with(waiting, move |waiting| {
        let wait = waiting.then(|| {
            let (loaded, handle) = abortable(async move { flags.wait_loaded().await });
            spawn_local(async move {
                if loaded.await.is_ok() {
                    update.force_update();
                }
            });
            handle
        });
        move || {
            if let Some(handle) = wait {
                handle.abort();
            }
        }
    });
}

#[component]
pub fn Country(props: &CountryProps) -> Html {
    let translate = use_translation();
    let services = use_service_context();
    let country_code = display_country_code(props.country_code.as_deref());
    use_loaded_flags(country_code.is_some());

    if let Some(code) = country_code.as_ref() {
        let country = t_safe(&translate, &format!("COUNTRY.{code}")).unwrap_or_else(|| code.clone());
        let flag_svg = services.flags.get_flag(code);
        return html! {
        <span class={classes!("tp__country", props.classes.as_ref())}>
            if let Some(svg) = flag_svg.as_ref() {
                <span class="tp__country__flag" aria-hidden="true">
                    // SAFETY: flags.dat is built offline by flags-builder from a trusted flag directory.
                    // If this source ever becomes user-controlled, replace this with sanitized SVG rendering.
                    {Html::from_html_unchecked(AttrValue::from(svg.clone()))}
                    </span>
            }
            <span class="tp__country__name">{&country}</span>
        </span>
        };
    }

    html! {}
}

#[cfg(test)]
mod tests {
    use super::display_country_code;

    #[test]
    fn display_country_code_filters_special_network_labels() {
        assert_eq!(display_country_code(Some("de")), Some("DE".to_string()));
        assert_eq!(display_country_code(Some("LOOPBACK")), None);
        assert_eq!(display_country_code(Some("LAN")), None);
        assert_eq!(display_country_code(Some("  ")), None);
    }
}
