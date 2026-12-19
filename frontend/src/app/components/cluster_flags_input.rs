use crate::i18n::use_translation;
use shared::model::ClusterFlags;
use yew::prelude::*;

#[derive(Clone, Copy, PartialEq, Debug, Default)]
pub enum ClusterFlagsInputMode {
    #[default]
    NoneIsAll,
    NoneIsNone,
    // An omitted value displays as all clusters, but removing the last selected
    // cluster stays an explicit empty selection instead of the omitted value.
    PreserveEmpty,
}

fn flags_for_value(mode: ClusterFlagsInputMode, value: Option<ClusterFlags>) -> ClusterFlags {
    value.unwrap_or_else(|| match mode {
        ClusterFlagsInputMode::NoneIsAll | ClusterFlagsInputMode::PreserveEmpty => ClusterFlags::all(),
        ClusterFlagsInputMode::NoneIsNone => ClusterFlags::empty(),
    })
}

fn emitted_cluster_flags(mode: ClusterFlagsInputMode, new_flags: ClusterFlags) -> Option<ClusterFlags> {
    if new_flags.is_empty() && mode != ClusterFlagsInputMode::PreserveEmpty {
        None
    } else {
        Some(new_flags)
    }
}

#[derive(Properties, Clone, PartialEq, Debug)]
pub struct ClusterFlagsInputProps {
    pub name: String,
    #[prop_or_default]
    pub value: Option<ClusterFlags>,
    #[prop_or_default]
    pub on_change: Callback<(String, Option<ClusterFlags>)>,
    #[prop_or_default]
    pub mode: ClusterFlagsInputMode,
    #[prop_or_default]
    pub short_labels: bool,
    #[prop_or_default]
    pub class: String,
}

#[component]
pub fn ClusterFlagsInput(props: &ClusterFlagsInputProps) -> Html {
    let translate = use_translation();

    let flags = use_state(|| flags_for_value(props.mode, props.value));
    {
        let set_flags = flags.clone();
        use_effect_with((props.value, props.mode), move |(val, cmode)| {
            set_flags.set(flags_for_value(*cmode, *val));
        });
    }

    let handle_flag_click = {
        let current_flags = flags.clone();
        let onchange = props.on_change.clone();
        let name = props.name.clone();
        let mode = props.mode;
        Callback::from(move |new_flag| {
            let mut new_flags = *current_flags;
            new_flags.toggle(new_flag);
            current_flags.set(new_flags);
            onchange.emit((name.clone(), emitted_cluster_flags(mode, new_flags)));
        })
    };

    let make_flag_handler = |flag: ClusterFlags| {
        let handle_flag_click = handle_flag_click.clone();
        Callback::from(move |_| handle_flag_click.emit(flag))
    };

    let handle_live_click = make_flag_handler(ClusterFlags::Live);
    let handle_vod_click = make_flag_handler(ClusterFlags::Vod);
    let handle_series_click = make_flag_handler(ClusterFlags::Series);
    let live_label = if props.short_labels { "LABEL.LIVE_SHORT" } else { "LABEL.LIVE" };
    let vod_label = if props.short_labels { "LABEL.VOD_SHORT" } else { "LABEL.VOD" };
    let series_label = if props.short_labels { "LABEL.SERIES_SHORT" } else { "LABEL.SERIES" };

    let render_cluster = || {
        html! {<>
        <span onclick={handle_live_click} class={classes!("noselect", "tp__chip", "tp__cluster-flags-input-live", if flags.intersects(ClusterFlags::Live) {"active"} else {""})}>{ translate.t(live_label) }</span>
        <span onclick={handle_vod_click} class={classes!("noselect", "tp__chip",  "tp__cluster-flags-input-vod", if flags.intersects(ClusterFlags::Vod)  {"active"} else {""})}>{ translate.t(vod_label) }</span>
        <span onclick={handle_series_click} class={classes!("noselect", "tp__chip", "tp__cluster-flags-input-series", if flags.intersects(ClusterFlags::Series)  {"active"} else {""})}>{ translate.t(series_label) }</span>
        </>}
    };

    if props.short_labels {
        html! {
            <div class={classes!("tp__cluster-flags-input", "tp__cluster-flags-input--short", "tp__proxy-type-input", &props.class)}>
                <span class={"tp__chip__group__sub tp__cluster-flags-input__mixed tp__proxy-type-input__mixed"}>
                    { render_cluster() }
                </span>
            </div>
        }
    } else {
        html! {
            <div class="tp__cluster-flags-input">
              { render_cluster() }
            </div>
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{emitted_cluster_flags, flags_for_value, ClusterFlagsInputMode};
    use shared::model::ClusterFlags;

    #[test]
    fn preserve_empty_mode_keeps_an_explicit_empty_selection() {
        assert_eq!(
            emitted_cluster_flags(ClusterFlagsInputMode::PreserveEmpty, ClusterFlags::empty()),
            Some(ClusterFlags::empty())
        );
        assert_eq!(
            emitted_cluster_flags(ClusterFlagsInputMode::PreserveEmpty, ClusterFlags::Vod),
            Some(ClusterFlags::Vod)
        );
        assert_eq!(flags_for_value(ClusterFlagsInputMode::PreserveEmpty, None), ClusterFlags::all());
        assert_eq!(
            flags_for_value(ClusterFlagsInputMode::PreserveEmpty, Some(ClusterFlags::empty())),
            ClusterFlags::empty()
        );
    }

    #[test]
    fn default_modes_still_emit_none_for_an_empty_selection() {
        assert_eq!(emitted_cluster_flags(ClusterFlagsInputMode::NoneIsAll, ClusterFlags::empty()), None);
        assert_eq!(emitted_cluster_flags(ClusterFlagsInputMode::NoneIsNone, ClusterFlags::empty()), None);
        assert_eq!(
            emitted_cluster_flags(ClusterFlagsInputMode::NoneIsAll, ClusterFlags::Live),
            Some(ClusterFlags::Live)
        );
        assert_eq!(flags_for_value(ClusterFlagsInputMode::NoneIsAll, None), ClusterFlags::all());
        assert_eq!(flags_for_value(ClusterFlagsInputMode::NoneIsNone, None), ClusterFlags::empty());
    }
}
