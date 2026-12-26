use crate::{
    app::components::{TabItem, TabSet},
    i18n::use_translation,
};
#[cfg(test)]
use std::collections::HashSet;
use std::rc::Rc;
use yew::prelude::*;

/// One tab of a config page: a stable id, a title key, an icon name and the tab content.
#[derive(Clone, Debug, PartialEq)]
pub struct ConfigTab {
    pub id: &'static str,
    pub title_key: &'static str,
    pub icon: &'static str,
    pub children: Html,
}

/// The id of the tab that is active at the start: the first tab.
pub fn initial_config_tab_id(tabs: &[ConfigTab]) -> Option<&'static str> { tabs.first().map(|tab| tab.id) }

/// True when every tab id occurs at most once.
#[cfg(test)]
pub fn config_tab_ids_unique(tabs: &[ConfigTab]) -> bool {
    let mut seen = HashSet::new();
    tabs.iter().all(|tab| seen.insert(tab.id))
}

#[derive(Properties, Clone, PartialEq)]
pub struct ConfigTabsProps {
    pub tabs: Rc<Vec<ConfigTab>>,
}

/// Groups a config page into tabs. The active tab stays in this component, so
/// switching between view and edit mode does not change it. Form state stays
/// in the page component.
#[component]
pub fn ConfigTabs(props: &ConfigTabsProps) -> Html {
    let translate = use_translation();
    let active_tab = use_state(|| initial_config_tab_id(&props.tabs).unwrap_or_default().to_string());
    let on_tab_change = {
        let active_tab = active_tab.clone();
        Callback::from(move |tab_id: String| active_tab.set(tab_id))
    };
    let tabs = Rc::new(
        props
            .tabs
            .iter()
            .map(|tab| TabItem {
                id: tab.id.to_string(),
                title: translate.t(tab.title_key),
                icon: tab.icon.to_string(),
                children: html! {
                    <div class="tp__config-tabs__body tp__config-view-page__body">{ tab.children.clone() }</div>
                },
                active_class: None,
                inactive_class: None,
                badge: None,
            })
            .collect::<Vec<TabItem>>(),
    );
    html! {
        <TabSet tabs={tabs} class="tp__config-tabs"
            active_tab={Some((*active_tab).clone())} on_tab_change={Some(on_tab_change)} />
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tab(id: &'static str) -> ConfigTab {
        ConfigTab { id, title_key: "LABEL.X", icon: "Settings", children: Html::default() }
    }

    fn tabs_from_ids(ids: &[&'static str]) -> Vec<ConfigTab> { ids.iter().map(|id| tab(id)).collect() }

    #[test]
    fn first_tab_is_the_initial_tab() {
        let tabs = tabs_from_ids(&["general", "paths", "network"]);
        assert_eq!(initial_config_tab_id(&tabs), Some("general"));
        assert_eq!(initial_config_tab_id(&[]), None);
    }

    #[test]
    fn tab_ids_must_be_unique() {
        assert!(config_tab_ids_unique(&tabs_from_ids(&["general", "paths", "network"])));
        assert!(config_tab_ids_unique(&tabs_from_ids(&["general"])));
        assert!(config_tab_ids_unique(&tabs_from_ids(&[])));
        assert!(!config_tab_ids_unique(&tabs_from_ids(&["general", "paths", "general"])));
    }

    #[test]
    fn every_config_page_has_unique_tab_ids_and_starts_on_its_first_tab() {
        let pages: &[&[&'static str]] = &[
            &super::super::main_config_view::MAIN_TAB_IDS,
            &super::super::api_config_view::API_TAB_IDS,
            &super::super::log_config_view::LOG_TAB_IDS,
            &super::super::messaging_config_view::MESSAGING_TAB_IDS,
            &super::super::webui_config_view::WEBUI_TAB_IDS,
            &super::super::recording_config_cards::RECORDING_TAB_IDS,
            &super::super::metadata_update_config_view::METADATA_TAB_IDS,
            &super::super::library_config_view::LIBRARY_TAB_IDS,
            &super::super::subsonic_config_view::SUBSONIC_TAB_IDS,
            &super::super::reverse_proxy_config_view::REVERSE_PROXY_TAB_IDS,
        ];
        for ids in pages {
            let tabs = tabs_from_ids(ids);
            assert!(!tabs.is_empty(), "a config page with tabs has at least one tab");
            assert!(config_tab_ids_unique(&tabs), "duplicate tab id in {ids:?}");
            assert_eq!(initial_config_tab_id(&tabs), ids.first().copied());
        }
    }
}
