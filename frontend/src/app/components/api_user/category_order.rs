use crate::{
    app::components::{
        pointer_reorder::{move_item, use_pointer_reorder},
        AppIcon, Card, CollapsePanel, IconButton, RadioButtonGroup,
    },
    i18n::use_translation,
};
use shared::model::{PlaylistClusterCategoriesDto, PlaylistClusterCategoryOrderDto, UserCategoryOrder, XtreamCluster};
use std::rc::Rc;
use yew::{classes, component, html, use_effect_with, use_state, Callback, Html, Properties};

const PROVIDER: &str = "provider";
const ASC: &str = "asc";
const DESC: &str = "desc";
const CUSTOM: &str = "custom";
const CATEGORY_ATTR: &str = "data-category-name";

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
    move_item(shown, from, to).map(UserCategoryOrder::Custom)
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
struct CustomCategoryOrderListProps {
    pub shown: Rc<Vec<String>>,
    pub on_change: Callback<UserCategoryOrder>,
}

#[component]
fn CustomCategoryOrderList(props: &CustomCategoryOrderListProps) -> Html {
    let translate = use_translation();
    let on_reorder = {
        let on_change = props.on_change.clone();
        Callback::from(move |names: Vec<String>| {
            on_change.emit(UserCategoryOrder::Custom(names));
        })
    };
    let reorder = use_pointer_reorder(props.shown.clone(), CATEGORY_ATTR, None, on_reorder);

    let move_to = {
        let shown = props.shown.clone();
        let on_change = props.on_change.clone();
        Rc::new(move |from: usize, to: usize| {
            if let Some(value) = moved(&shown, from, to) {
                on_change.emit(value);
            }
        })
    };

    let last = props.shown.len().saturating_sub(1);
    let drag_label = translate.t("LABEL.CATEGORY_ORDER_DRAG");
    let up_label = translate.t("LABEL.MOVE_UP");
    let down_label = translate.t("LABEL.MOVE_DOWN");

    let rows = props
        .shown
        .iter()
        .enumerate()
        .map(|(index, name)| {
            let is_moving = reorder.dragging.as_deref() == Some(name.as_str());
            let pointerdown = reorder.handle_pointerdown(name);
            let keydown = reorder.handle_keydown(name);
            let step = |btn_name: &'static str, icon: &'static str, hint: String, to: Option<usize>| {
                let move_to = move_to.clone();
                html! {
                    <IconButton name={btn_name} icon={icon} hint={hint.clone()} aria_label={Some(hint)}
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
                <div
                    key={name.clone()}
                    data-category-name={name.clone()}
                    class={classes!(
                        "tp__api-user-category-order__row",
                        "tp__api-user-category-order__row--custom",
                        is_moving.then_some("tp__api-user-category-order__row--moving"),
                    )}
                >
                    <button
                        type="button"
                        class="tp__api-user-category-order__handle tp__icon-button"
                        title={drag_label.clone()}
                        aria-label={drag_label.clone()}
                        onpointerdown={pointerdown}
                        onkeydown={keydown}
                    >
                        <AppIcon name="DragHandle"/>
                    </button>
                    <span class="tp__api-user-category-order__name">{ name }</span>
                    { step("up", "ArrowUp", up_label.clone(), index.checked_sub(1)) }
                    { step("down", "ArrowDown", down_label.clone(), (index < last).then_some(index + 1)) }
                </div>
            }
        })
        .collect::<Html>();

    html! {
        <div
            ref={reorder.list_ref}
            class={classes!(
                "tp__api-user-category-order__list",
                reorder.dragging.is_some().then_some("tp__api-user-category-order__list--dragging"),
            )}
            onpointermove={reorder.on_pointer_move}
            onpointerup={reorder.on_pointer_up}
            onpointercancel={reorder.on_pointer_cancel.clone()}
            onlostpointercapture={reorder.on_pointer_cancel}
        >
            { rows }
        </div>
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

        let list = if custom {
            let on_custom_change = {
                let update = update.clone();
                Callback::from(move |value: UserCategoryOrder| {
                    update(cluster, Some(value));
                })
            };
            html! { <CustomCategoryOrderList shown={shown} on_change={on_custom_change}/> }
        } else {
            let rows = shown.iter().map(|name| {
                html! { <div key={name.clone()} class="tp__api-user-category-order__row">{ name }</div> }
            });
            html! { <div class="tp__api-user-category-order__list">{ for rows }</div> }
        };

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
                    { list }
                </CollapsePanel>
            </Card>
        }
    };

    html! {
        <div class="tp__api-user-category-order">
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
