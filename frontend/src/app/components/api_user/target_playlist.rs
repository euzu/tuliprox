pub use crate::app::components::bouquet_editor::BouquetSelection;
use crate::{
    app::components::{bouquet_editor::BouquetEditor, RadioButtonGroup},
    hooks::use_service_context,
    i18n::use_translation,
};
use shared::model::{PlaylistClusterBouquetDto, PlaylistClusterCategoriesDto, TargetBouquetMode};
use std::{cell::RefCell, collections::HashMap, rc::Rc};
use yew::prelude::*;

const WHITELIST: &str = "whitelist";
const BLACKLIST: &str = "blacklist";

/// The groups of `available` whose selection state is `false`.
fn unselected_groups(selection: &HashMap<String, bool>, available: Option<&Vec<String>>) -> Option<Vec<String>> {
    available.map(|groups| {
        let mut unselected: Vec<String> =
            groups.iter().filter(|group| !selection.get(*group).copied().unwrap_or(false)).cloned().collect();
        unselected.sort_unstable();
        unselected.dedup();
        unselected
    })
}

/// Converts the selection of one mode into the selection of the other mode with the same
/// visible groups: the groups a whitelist keeps are the groups a blacklist does not exclude.
fn invert_selection(
    selection: &BouquetSelection,
    categories: Option<&PlaylistClusterCategoriesDto>,
) -> PlaylistClusterBouquetDto {
    PlaylistClusterBouquetDto {
        live: unselected_groups(&selection.live, categories.and_then(|c| c.live.as_ref())),
        vod: unselected_groups(&selection.vod, categories.and_then(|c| c.vod.as_ref())),
        series: unselected_groups(&selection.series, categories.and_then(|c| c.series.as_ref())),
    }
}

/// A whitelist cannot store "hide every group of a cluster": an empty whitelist list means
/// unrestricted. Such a selection must stay a blacklist.
fn hides_a_whole_cluster(
    whitelist: &PlaylistClusterBouquetDto,
    categories: Option<&PlaylistClusterCategoriesDto>,
) -> bool {
    let hides = |selected: Option<&Vec<String>>, available: Option<&Vec<String>>| {
        available.is_some_and(|available| !available.is_empty()) && selected.is_some_and(Vec::is_empty)
    };
    hides(whitelist.live.as_ref(), categories.and_then(|c| c.live.as_ref()))
        || hides(whitelist.vod.as_ref(), categories.and_then(|c| c.vod.as_ref()))
        || hides(whitelist.series.as_ref(), categories.and_then(|c| c.series.as_ref()))
}

fn selection_from(bouquet: &PlaylistClusterBouquetDto) -> BouquetSelection {
    let selected = |groups: Option<&Vec<String>>| {
        groups.map(|groups| groups.iter().map(|group| (group.clone(), true)).collect()).unwrap_or_default()
    };
    BouquetSelection {
        live: selected(bouquet.live.as_ref()),
        vod: selected(bouquet.vod.as_ref()),
        series: selected(bouquet.series.as_ref()),
    }
}

#[derive(Properties, PartialEq)]
pub struct UserTargetPlaylistProps {
    pub categories: Option<PlaylistClusterCategoriesDto>,
    pub bouquet: Option<PlaylistClusterBouquetDto>,
    #[prop_or_default]
    pub mode: TargetBouquetMode,
    pub on_change: Callback<(TargetBouquetMode, Rc<RefCell<BouquetSelection>>)>,
}

/// A mode switch made in the editor, valid for the loaded bouquet it was made on.
#[derive(Default)]
struct ModeSwitch {
    loaded: Option<(TargetBouquetMode, Option<PlaylistClusterBouquetDto>)>,
    mode: Option<TargetBouquetMode>,
    bouquet: Option<PlaylistClusterBouquetDto>,
    /// Remounts the mode radio after a refused switch, so that it shows the kept mode again.
    refused: u32,
    /// Set when the editor has reported the selection of the loaded bouquet; a switch before
    /// that would invert an empty selection.
    selection_ready: bool,
}

#[component]
pub fn UserTargetPlaylist(props: &UserTargetPlaylistProps) -> Html {
    let translate = use_translation();
    let services = use_service_context();
    let force_update = use_force_update();
    let mode_switch = use_mut_ref(ModeSwitch::default);
    let mode_ref = use_mut_ref(|| props.mode);
    let current_selection = use_mut_ref(BouquetSelection::default);

    // The effective mode is resolved during render, before any effect runs: the editor reports
    // its initial selection from its own effect, which runs before the effects of this component.
    let (mode, bouquet) = {
        let mut switch = mode_switch.borrow_mut();
        let loaded = (props.mode, props.bouquet.clone());
        if switch.loaded.as_ref() != Some(&loaded) {
            *switch = ModeSwitch { loaded: Some(loaded), ..ModeSwitch::default() };
        }
        (switch.mode.unwrap_or(props.mode), switch.bouquet.clone().or_else(|| props.bouquet.clone()))
    };
    *mode_ref.borrow_mut() = mode;

    let on_selection = {
        let on_change = props.on_change.clone();
        let mode_ref = mode_ref.clone();
        let mode_switch = mode_switch.clone();
        let current_selection = current_selection.clone();
        Callback::from(move |selection: Rc<RefCell<BouquetSelection>>| {
            *current_selection.borrow_mut() = selection.borrow().clone();
            mode_switch.borrow_mut().selection_ready = true;
            on_change.emit((*mode_ref.borrow(), selection));
        })
    };

    let on_mode_change = {
        let mode_ref = mode_ref.clone();
        let mode_switch = mode_switch.clone();
        let current_selection = current_selection.clone();
        let categories = props.categories.clone();
        let on_change = props.on_change.clone();
        let translate = translate.clone();
        Callback::from(move |selected: Rc<Vec<String>>| {
            let new_mode = match selected.first().map(String::as_str) {
                Some(BLACKLIST) => TargetBouquetMode::Blacklist,
                _ => TargetBouquetMode::Whitelist,
            };
            if new_mode == *mode_ref.borrow() {
                return;
            }
            if !mode_switch.borrow().selection_ready {
                mode_switch.borrow_mut().refused += 1;
                force_update.force_update();
                return;
            }
            let inverted = invert_selection(&current_selection.borrow(), categories.as_ref());
            if new_mode == TargetBouquetMode::Whitelist && hides_a_whole_cluster(&inverted, categories.as_ref()) {
                mode_switch.borrow_mut().refused += 1;
                services.toastr.warning(translate.t("MESSAGES.USER_BOUQUET.WHITELIST_HIDES_CLUSTER"));
                force_update.force_update();
                return;
            }
            let selection = selection_from(&inverted);
            {
                let mut switch = mode_switch.borrow_mut();
                switch.mode = Some(new_mode);
                switch.bouquet = Some(inverted);
            }
            *mode_ref.borrow_mut() = new_mode;
            *current_selection.borrow_mut() = selection.clone();
            on_change.emit((new_mode, Rc::new(RefCell::new(selection))));
            force_update.force_update();
        })
    };

    let selected_mode = Rc::new(vec![match mode {
        TargetBouquetMode::Whitelist => WHITELIST.to_string(),
        TargetBouquetMode::Blacklist => BLACKLIST.to_string(),
    }]);

    html! {
        <>
            <div class="tp__api-user-target-playlist-mode">
                <strong>{ translate.t("LABEL.SELECTION_MODE") }</strong>
                <RadioButtonGroup
                    key={mode_switch.borrow().refused}
                    multi_select={false}
                    none_allowed={false}
                    on_select={on_mode_change}
                    options={Rc::new(vec![WHITELIST.to_string(), BLACKLIST.to_string()])}
                    labels={Rc::new(vec![
                        translate.t("LABEL.WHITELIST_INCLUDE_SELECTED"),
                        translate.t("LABEL.BLACKLIST_EXCLUDE_SELECTED"),
                    ])}
                    selected={selected_mode}
                />
            </div>
            <BouquetEditor
                categories={props.categories.clone()}
                bouquet={bouquet}
                select_all_when_unrestricted={mode == TargetBouquetMode::Whitelist}
                on_change={on_selection.clone()}
                on_initialize={on_selection}
            />
        </>
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_whitelist_that_hides_a_whole_cluster_is_detected() {
        let categories =
            PlaylistClusterCategoriesDto { live: Some(vec!["News".to_string()]), vod: Some(Vec::new()), series: None };
        let hides_live = PlaylistClusterBouquetDto { live: Some(Vec::new()), vod: Some(Vec::new()), series: None };
        let keeps_live =
            PlaylistClusterBouquetDto { live: Some(vec!["News".to_string()]), vod: Some(Vec::new()), series: None };
        assert!(hides_a_whole_cluster(&hides_live, Some(&categories)));
        assert!(!hides_a_whole_cluster(&keeps_live, Some(&categories)));
    }

    #[test]
    fn inverting_keeps_the_visible_groups() {
        let categories = PlaylistClusterCategoriesDto {
            live: Some(vec!["News".to_string(), "Sports".to_string(), "Kids".to_string()]),
            vod: None,
            series: Some(vec!["Drama".to_string()]),
        };
        let selection = BouquetSelection {
            live: HashMap::from([("News".to_string(), true), ("Sports".to_string(), false)]),
            vod: HashMap::new(),
            series: HashMap::from([("Drama".to_string(), true)]),
        };

        assert_eq!(
            invert_selection(&selection, Some(&categories)),
            PlaylistClusterBouquetDto {
                live: Some(vec!["Kids".to_string(), "Sports".to_string()]),
                vod: None,
                series: Some(Vec::new()),
            }
        );
    }
}
