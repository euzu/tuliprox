use crate::{
    app::components::{AppIcon, Card, CollapsePanel, IconButton, RadioButtonGroup},
    i18n::use_translation,
};
use shared::model::{PlaylistClusterCategoriesDto, PlaylistClusterCategoryOrderDto, UserCategoryOrder, XtreamCluster};
use std::{cell::RefCell, rc::Rc};
use yew::prelude::*;

const PROVIDER: &str = "provider";
const ASC: &str = "asc";
const DESC: &str = "desc";
const CUSTOM: &str = "custom";

const CLUSTERS: [XtreamCluster; 3] = [XtreamCluster::Live, XtreamCluster::Video, XtreamCluster::Series];

fn cluster_order(order: &PlaylistClusterCategoryOrderDto, cluster: XtreamCluster) -> Option<&UserCategoryOrder> {
    match cluster {
        XtreamCluster::Live => order.live.as_ref(),
        XtreamCluster::Video => order.vod.as_ref(),
        XtreamCluster::Series => order.series.as_ref(),
    }
}

fn set_cluster_order(
    order: &mut PlaylistClusterCategoryOrderDto,
    cluster: XtreamCluster,
    value: Option<UserCategoryOrder>,
) {
    match cluster {
        XtreamCluster::Live => order.live = value,
        XtreamCluster::Video => order.vod = value,
        XtreamCluster::Series => order.series = value,
    }
}

fn cluster_categories(categories: &PlaylistClusterCategoriesDto, cluster: XtreamCluster) -> &[String] {
    match cluster {
        XtreamCluster::Live => categories.live.as_deref(),
        XtreamCluster::Video => categories.vod.as_deref(),
        XtreamCluster::Series => categories.series.as_deref(),
    }
    .unwrap_or_default()
}

/// The categories as a client receives them: the provider order with the user order applied.
/// Names are unique in the result: the order works by name.
pub fn ordered_categories(categories: &[String], order: Option<&UserCategoryOrder>) -> Vec<String> {
    let mut seen = std::collections::HashSet::with_capacity(categories.len());
    let mut ordered: Vec<String> = categories.iter().filter(|name| seen.insert(name.as_str())).cloned().collect();
    if let Some(order) = order {
        order.sort_by_name(&mut ordered, String::as_str);
    }
    ordered
}

/// Moves one category of the shown list and stores the complete shown list as custom order,
/// so that the categories the user did not move keep their place.
pub fn moved(shown: &[String], from: usize, to: usize) -> Option<UserCategoryOrder> {
    if from >= shown.len() || to >= shown.len() || from == to {
        return None;
    }
    let mut names = shown.to_vec();
    let name = names.remove(from);
    names.insert(to, name);
    Some(UserCategoryOrder::Custom(names))
}

fn mode_key(order: Option<&UserCategoryOrder>) -> &'static str {
    match order {
        None => PROVIDER,
        Some(UserCategoryOrder::Asc) => ASC,
        Some(UserCategoryOrder::Desc) => DESC,
        Some(UserCategoryOrder::Custom(_)) => CUSTOM,
    }
}

#[derive(Properties, PartialEq)]
pub struct CategoryOrderEditorProps {
    pub categories: Option<PlaylistClusterCategoriesDto>,
    pub order: Option<PlaylistClusterCategoryOrderDto>,
    pub on_change: Callback<PlaylistClusterCategoryOrderDto>,
}

#[component]
pub fn CategoryOrderEditor(props: &CategoryOrderEditorProps) -> Html {
    let translate = use_translation();
    let order = use_state(|| props.order.clone().unwrap_or_default());
    let drag = use_mut_ref(|| None::<(XtreamCluster, usize)>);

    {
        let order = order.clone();
        use_effect_with(props.order.clone(), move |loaded| {
            order.set(loaded.clone().unwrap_or_default());
            || {}
        });
    }

    let update = {
        let order = order.clone();
        let on_change = props.on_change.clone();
        Rc::new(move |cluster: XtreamCluster, value: Option<UserCategoryOrder>| {
            let mut next = (*order).clone();
            set_cluster_order(&mut next, cluster, value);
            on_change.emit(next.clone());
            order.set(next);
        })
    };

    let Some(categories) = props.categories.as_ref() else {
        return html! {};
    };

    let render_cluster = |cluster: XtreamCluster| {
        let available = cluster_categories(categories, cluster);
        if available.is_empty() {
            return html! {};
        }
        let current = cluster_order(&order, cluster);
        let shown = Rc::new(ordered_categories(available, current));
        let custom = matches!(current, Some(UserCategoryOrder::Custom(_)));
        let last = shown.len() - 1;

        let on_mode = {
            let update = update.clone();
            let shown = shown.clone();
            let current_mode = mode_key(current);
            Callback::from(move |selected: Rc<Vec<String>>| {
                // A click on the active mode must not rebuild a custom order from the shown list,
                // which would drop listed categories the target does not publish at the moment.
                if selected.first().map(String::as_str) == Some(current_mode) {
                    return;
                }
                let value = match selected.first().map(String::as_str) {
                    Some(ASC) => Some(UserCategoryOrder::Asc),
                    Some(DESC) => Some(UserCategoryOrder::Desc),
                    // Custom starts from the order shown now.
                    Some(CUSTOM) => Some(UserCategoryOrder::Custom(shown.as_ref().clone())),
                    _ => None,
                };
                update(cluster, value);
            })
        };
        let move_to = {
            let update = update.clone();
            let shown = shown.clone();
            Rc::new(move |from: usize, to: usize| {
                if let Some(value) = moved(&shown, from, to) {
                    update(cluster, Some(value));
                }
            })
        };

        let rows = shown.iter().enumerate().map(|(index, name)| {
            if !custom {
                return html! { <div key={name.clone()} class="tp__api-user-category-order__row">{ name }</div> };
            }
            let ondragstart = {
                let drag = drag.clone();
                Callback::from(move |event: DragEvent| {
                    *drag.borrow_mut() = Some((cluster, index));
                    if let Some(transfer) = event.data_transfer() {
                        transfer.set_effect_allowed("move");
                        let _ = transfer.set_data("text/plain", &index.to_string());
                    }
                })
            };
            let ondragend = {
                let drag = drag.clone();
                Callback::from(move |_: DragEvent| *drag.borrow_mut() = None)
            };
            let ondragover = Callback::from(|event: DragEvent| event.prevent_default());
            let ondrop = {
                let drag: Rc<RefCell<Option<(XtreamCluster, usize)>>> = drag.clone();
                let move_to = move_to.clone();
                Callback::from(move |event: DragEvent| {
                    event.prevent_default();
                    let dragged = drag.borrow_mut().take();
                    if let Some((drag_cluster, from)) = dragged {
                        if drag_cluster == cluster {
                            move_to(from, index);
                        }
                    }
                })
            };
            let step = |name: &'static str, icon: &'static str, hint: String, to: Option<usize>| {
                let move_to = move_to.clone();
                html! {
                    <IconButton name={name} icon={icon} hint={hint.clone()} aria_label={Some(hint)}
                        aria_disabled={Some(to.is_none())}
                        class={if to.is_none() { "disabled" } else { "" }}
                        onclick={Callback::from(move |_| {
                            if let Some(to) = to {
                                move_to(index, to);
                            }
                        })}/>
                }
            };
            html! {
                <div key={name.clone()} class="tp__api-user-category-order__row tp__api-user-category-order__row--custom"
                    ondragover={ondragover} ondrop={ondrop}>
                    <span class="tp__api-user-category-order__handle" draggable="true"
                        title={translate.t("LABEL.CATEGORY_ORDER_DRAG")}
                        ondragstart={ondragstart} ondragend={ondragend}>
                        <AppIcon name="DragHandle"/>
                    </span>
                    <span class="tp__api-user-category-order__name">{ name }</span>
                    { step("up", "ArrowUp", translate.t("LABEL.MOVE_UP"), index.checked_sub(1)) }
                    { step("down", "ArrowDown", translate.t("LABEL.MOVE_DOWN"), (index < last).then_some(index + 1)) }
                </div>
            }
        });

        let cluster_name = translate.t(match cluster {
            XtreamCluster::Live => "LABEL.LIVE",
            XtreamCluster::Video => "LABEL.MOVIE",
            XtreamCluster::Series => "LABEL.SERIES",
        });
        html! {
            <Card>
                <CollapsePanel expanded={false} label={Some(cluster_name.clone())} title_content={html! {
                    <div class="tp__api-user-category-order__header">
                        <strong>{ cluster_name }</strong>
                        <RadioButtonGroup
                            multi_select={false}
                            none_allowed={false}
                            on_select={on_mode}
                            options={Rc::new(vec![PROVIDER.to_string(), ASC.to_string(), DESC.to_string(), CUSTOM.to_string()])}
                            labels={Rc::new(vec![
                                translate.t("LABEL.CATEGORY_ORDER_PROVIDER"),
                                translate.t("LABEL.CATEGORY_ORDER_ASC"),
                                translate.t("LABEL.CATEGORY_ORDER_DESC"),
                                translate.t("LABEL.CATEGORY_ORDER_CUSTOM"),
                            ])}
                            selected={Rc::new(vec![mode_key(current).to_string()])}
                        />
                    </div>
                }}>
                    <div class="tp__api-user-category-order__list">{ for rows }</div>
                </CollapsePanel>
            </Card>
        }
    };

    html! {
        <div class="tp__api-user-category-order">
            <h2>{ translate.t("LABEL.CATEGORY_ORDER") }</h2>
            <p class="tp__api-user-category-order__hint">{ translate.t("LABEL.CATEGORY_ORDER_HINT") }</p>
            { for CLUSTERS.into_iter().map(render_cluster) }
        </div>
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn names(values: &[&str]) -> Vec<String> { values.iter().map(ToString::to_string).collect() }

    #[test]
    fn moving_stores_the_complete_shown_list() {
        let shown = names(&["A", "B", "C"]);
        assert_eq!(moved(&shown, 2, 0), Some(UserCategoryOrder::Custom(names(&["C", "A", "B"]))));
        assert_eq!(moved(&shown, 0, 1), Some(UserCategoryOrder::Custom(names(&["B", "A", "C"]))));
        assert_eq!(moved(&shown, 1, 1), None);
        assert_eq!(moved(&shown, 3, 0), None);
    }

    #[test]
    fn shown_order_matches_the_server_order() {
        let available = names(&["b", "C", "A"]);
        assert_eq!(ordered_categories(&available, None), names(&["b", "C", "A"]));
        assert_eq!(ordered_categories(&available, Some(&UserCategoryOrder::Asc)), names(&["A", "b", "C"]));
        let custom = UserCategoryOrder::Custom(names(&["C"]));
        assert_eq!(ordered_categories(&available, Some(&custom)), names(&["C", "b", "A"]));
        assert_eq!(ordered_categories(&names(&["A", "B", "A"]), None), names(&["A", "B"]));
    }
}
