//! Editor for a target's `favourites`: entries that duplicate matching
//! channels into a favourite group after all transformations.

use super::list_ops::{delete_at, filter_error, list_to_option, move_down, move_up};
use crate::{
    app::components::{
        define_table_columns, input::Input, make_translated_header_callback, selection_first, ContentDialog,
        DropDownOption, DropDownSelection, FilterInput, IconButton, Select, Table, TableDefinition, TextButton,
        ToggleSwitch,
    },
    config_field_child,
    i18n::use_translation,
    model::{DialogAction, DialogActions, DialogResult},
};
use shared::model::{ConfigFavouritesDto, PatternTemplate, XtreamCluster};
use std::{rc::Rc, str::FromStr, sync::Arc};
use web_sys::window;
use yew::{create_portal, prelude::*};

define_table_columns! {
    enum FavouritesColumn {
        Actions => ("actions", "TABLE_COLUMNS.ACTIONS") {
            can_hide: false,
            content: false,
            header_label: Some("LABEL.EMPTY"),
        },
        Cluster => ("cluster", "LABEL.CLUSTER") { can_hide: false },
        Group => ("group", "LABEL.GROUP") { can_hide: false },
        Filter => ("filter", "LABEL.FILTER") { can_hide: false },
    }
}

/// The clusters a favourite entry may target, in picker order.
pub const FAVOURITE_CLUSTERS: [(XtreamCluster, &str); 3] = [
    (XtreamCluster::Live, "LABEL.CLUSTER_LIVE"),
    (XtreamCluster::Video, "LABEL.CLUSTER_VIDEO"),
    (XtreamCluster::Series, "LABEL.CLUSTER_SERIES"),
];

/// Why a favourite entry cannot be saved.
#[derive(Debug, Clone, PartialEq)]
pub enum FavouriteError {
    GroupEmpty,
    FilterInvalid(String),
}

/// The first reason a favourite entry cannot be saved, if any. The group
/// name is kept verbatim on save; only a blank name is rejected.
pub fn favourite_error(group: &str, filter: &str, templates: Option<&[PatternTemplate]>) -> Option<FavouriteError> {
    if group.trim().is_empty() {
        return Some(FavouriteError::GroupEmpty);
    }
    filter_error(filter, templates).map(FavouriteError::FilterInvalid)
}

/// Replace the entry at `editing`, or append when there is no edited entry.
pub fn upsert_favourite(entries: &mut Vec<ConfigFavouritesDto>, editing: Option<usize>, entry: ConfigFavouritesDto) {
    match editing {
        Some(index) => {
            if let Some(current) = entries.get_mut(index) {
                *current = entry;
            }
        }
        None => entries.push(entry),
    }
}

fn cluster_from_value(value: &str) -> Option<XtreamCluster> { XtreamCluster::from_str(value).ok() }

#[derive(Properties, Clone, PartialEq)]
pub struct TargetFavouritesEditorProps {
    pub favourites: Rc<Vec<ConfigFavouritesDto>>,
    #[prop_or_else(Callback::noop)]
    pub on_change: Callback<Option<Vec<ConfigFavouritesDto>>>,
    #[prop_or(true)]
    pub readonly: bool,
    #[prop_or_default]
    pub templates: Option<Vec<PatternTemplate>>,
}

#[component]
pub fn TargetFavouritesEditor(props: &TargetFavouritesEditorProps) -> Html {
    let translate = use_translation();
    let favourites = Rc::clone(&props.favourites);
    let on_change = props.on_change.clone();
    let readonly = props.readonly;
    let templates = props.templates.clone();

    let dialog_open = use_state(|| false);
    let editing = use_state(|| None::<usize>);
    let draft_cluster = use_state(|| XtreamCluster::Live);
    let draft_group = use_state(String::new);
    let draft_filter = use_state(String::new);
    let draft_match_as_ascii = use_state(|| false);

    let open_add = {
        let dialog_open = dialog_open.clone();
        let editing = editing.clone();
        let draft_cluster = draft_cluster.clone();
        let draft_group = draft_group.clone();
        let draft_filter = draft_filter.clone();
        let draft_match_as_ascii = draft_match_as_ascii.clone();
        Callback::from(move |_: String| {
            editing.set(None);
            draft_cluster.set(XtreamCluster::Live);
            draft_group.set(String::new());
            draft_filter.set(String::new());
            draft_match_as_ascii.set(false);
            dialog_open.set(true);
        })
    };

    let open_edit = {
        let dialog_open = dialog_open.clone();
        let editing = editing.clone();
        let draft_cluster = draft_cluster.clone();
        let draft_group = draft_group.clone();
        let draft_filter = draft_filter.clone();
        let draft_match_as_ascii = draft_match_as_ascii.clone();
        let favourites = Rc::clone(&favourites);
        Callback::from(move |index: usize| {
            if let Some(entry) = favourites.get(index) {
                editing.set(Some(index));
                draft_cluster.set(entry.cluster);
                draft_group.set(entry.group.to_string());
                draft_filter.set(entry.filter.clone());
                draft_match_as_ascii.set(entry.match_as_ascii);
                dialog_open.set(true);
            }
        })
    };

    let entry_error = favourite_error(&draft_group, &draft_filter, templates.as_deref());

    let handle_dialog_result = {
        let dialog_open = dialog_open.clone();
        let editing = editing.clone();
        let draft_cluster = draft_cluster.clone();
        let draft_group = draft_group.clone();
        let draft_filter = draft_filter.clone();
        let draft_match_as_ascii = draft_match_as_ascii.clone();
        let favourites = Rc::clone(&favourites);
        let templates = templates.clone();
        let on_change = on_change.clone();
        Callback::from(move |result: DialogResult| {
            if result != DialogResult::Ok {
                dialog_open.set(false);
                return;
            }
            if favourite_error(&draft_group, &draft_filter, templates.as_deref()).is_some() {
                return;
            }
            let entry = ConfigFavouritesDto {
                cluster: *draft_cluster,
                group: Arc::<str>::from((*draft_group).clone().as_str()),
                filter: (*draft_filter).clone(),
                match_as_ascii: *draft_match_as_ascii,
                t_filter: None,
            };
            let mut updated = (*favourites).clone();
            upsert_favourite(&mut updated, *editing, entry);
            on_change.emit(list_to_option(updated));
            dialog_open.set(false);
        })
    };

    let on_cluster_select = {
        let draft_cluster = draft_cluster.clone();
        Callback::from(move |(_name, selection): (String, DropDownSelection)| {
            if let Some(value) = selection_first(&selection) {
                if let Some(cluster) = cluster_from_value(value) {
                    draft_cluster.set(cluster);
                }
            }
        })
    };

    let on_group_change = {
        let draft_group = draft_group.clone();
        Callback::from(move |value: String| draft_group.set(value))
    };

    let on_filter_change = {
        let draft_filter = draft_filter.clone();
        Callback::from(move |value: Option<String>| draft_filter.set(value.unwrap_or_default()))
    };

    let on_match_as_ascii_change = {
        let draft_match_as_ascii = draft_match_as_ascii.clone();
        Callback::from(move |value: bool| draft_match_as_ascii.set(value))
    };

    let render_data_cell = {
        let translator = translate.clone();
        let on_change = on_change.clone();
        let favourites = Rc::clone(&favourites);
        let open_edit = open_edit.clone();
        let favourite_count = favourites.len();
        Callback::<(usize, usize, Rc<ConfigFavouritesDto>), Html>::from(
            move |(row, col, item): (usize, usize, Rc<ConfigFavouritesDto>)| match FavouritesColumn::from_index(col) {
                Some(FavouritesColumn::Actions) => {
                    if readonly {
                        html! {}
                    } else {
                        let make_cb = |op: fn(&mut Vec<ConfigFavouritesDto>, usize)| {
                            let favourites = Rc::clone(&favourites);
                            let on_change = on_change.clone();
                            Callback::from(move |(_name, _event): (String, MouseEvent)| {
                                let mut updated = (*favourites).clone();
                                op(&mut updated, row);
                                on_change.emit(list_to_option(updated));
                            })
                        };
                        let edit_cb = {
                            let open_edit = open_edit.clone();
                            Callback::from(move |(_name, _event): (String, MouseEvent)| open_edit.emit(row))
                        };
                        html! {
                            <div class="tp__target-favourites-editor__actions">
                                <IconButton name={format!("edit-favourite-{row}")} icon="Edit"
                                    hint={translator.t("LABEL.EDIT")} onclick={edit_cb} />
                                <IconButton name={format!("move-up-favourite-{row}")} icon="ArrowUp"
                                    hint={translator.t("LABEL.MOVE_UP")} aria_disabled={row == 0}
                                    onclick={make_cb(|items, index| move_up(items, index))} />
                                <IconButton name={format!("move-down-favourite-{row}")} icon="ArrowDown"
                                    hint={translator.t("LABEL.MOVE_DOWN")} aria_disabled={row + 1 >= favourite_count}
                                    onclick={make_cb(|items, index| move_down(items, index))} />
                                <IconButton name={format!("delete-favourite-{row}")} icon="Delete"
                                    hint={translator.t("LABEL.DELETE")} onclick={make_cb(delete_at)} />
                            </div>
                        }
                    }
                }
                Some(FavouritesColumn::Cluster) => {
                    let key = FAVOURITE_CLUSTERS
                        .iter()
                        .find(|(cluster, _)| *cluster == item.cluster)
                        .map_or("LABEL.CLUSTER", |(_, key)| *key);
                    html! { translator.t(key) }
                }
                Some(FavouritesColumn::Group) => html! { item.group.to_string() },
                Some(FavouritesColumn::Filter) => html! { item.filter.clone() },
                None => html! {},
            },
        )
    };

    let table_definition = {
        let items = if favourites.is_empty() {
            None
        } else {
            Some(Rc::new(favourites.iter().cloned().map(Rc::new).collect::<Vec<_>>()))
        };
        Rc::new(TableDefinition::<ConfigFavouritesDto> {
            table_id: "target.favourites".into(),
            columns: Rc::new(FavouritesColumn::columns()),
            row_key: Callback::from(|(index, _item): (usize, Rc<ConfigFavouritesDto>)| index.to_string().into()),
            items,
            on_sort: Callback::noop(),
            render_header_cell: make_translated_header_callback(translate.clone(), |index| {
                FavouritesColumn::from_index(index).map(FavouritesColumn::header_label)
            }),
            render_data_cell,
        })
    };

    let cluster_options = Rc::new(
        FAVOURITE_CLUSTERS
            .iter()
            .map(|(cluster, key)| {
                DropDownOption::new(cluster.as_stream_type(), html! { translate.t(key) }, *draft_cluster == *cluster)
            })
            .collect::<Vec<_>>(),
    );

    let dialog_actions = DialogActions {
        left: Some(vec![DialogAction::new(
            "close",
            "LABEL.CANCEL",
            DialogResult::Cancel,
            Some("Cancel".to_string()),
            Some("secondary".to_string()),
        )]),
        right: vec![DialogAction::new(
            "submit",
            "LABEL.OK",
            DialogResult::Ok,
            Some("Accept".to_string()),
            Some("primary".to_string()),
        )
        .with_disabled(entry_error.is_some())],
    };

    let dialog_title = if editing.is_some() { "LABEL.EDIT_FAVOURITE" } else { "LABEL.ADD_FAVOURITE" };
    let group_error_text =
        (entry_error == Some(FavouriteError::GroupEmpty)).then(|| translate.t("LABEL.FAVOURITES_GROUP_EMPTY"));
    let filter_error_text = match &entry_error {
        Some(FavouriteError::FilterInvalid(detail)) => {
            Some(format!("{} {detail}", translate.t("LABEL.FILTER_INVALID")))
        }
        _ => None,
    };

    html! {
        <div class="tp__target-favourites-editor">
            if !readonly {
                <div class="tp__target-favourites-editor__toolbar">
                    <TextButton name="add_favourite" icon="Add" class="primary"
                        title={translate.t("LABEL.ADD_FAVOURITE")} onclick={open_add} />
                </div>
            }
            <Table<ConfigFavouritesDto> definition={table_definition} />
            if *dialog_open && !readonly {
                {{
                    let dialog = html! {
                        <ContentDialog
                            content={html! {
                                <div class="tp__target-favourites-editor__dialog">
                                    <h2>{ translate.t(dialog_title) }</h2>
                                    { config_field_child!(translate.t("LABEL.CLUSTER"), "TARGET_FORM.FAVOURITES_CLUSTER", "TARGET_FORM.FAVOURITES_CLUSTER", {
                                        html! {
                                            <Select
                                                name={"favourite_cluster"} aria_label={Some(translate.t("LABEL.CLUSTER"))}
                                                multi_select={false}
                                                options={cluster_options}
                                                on_select={on_cluster_select}
                                            />
                                        }
                                    }) }
                                    <Input
                                        label={Some(translate.t("LABEL.GROUP"))}
                                        name={"favourite_group".to_string()}
                                        value={(*draft_group).clone()}
                                        hint_key={Some("TARGET_FORM.FAVOURITES_GROUP".to_string())}
                                        error={group_error_text.clone()}
                                        on_change={Some(on_group_change)}
                                    />
                                    { config_field_child!(translate.t("LABEL.FILTER"), "TARGET_FORM.FAVOURITES_FILTER", "TARGET_FORM.FAVOURITES_FILTER", {
                                        html! {
                                            <div class="tp__target-favourites-editor__filter">
                                                <FilterInput filter={Some((*draft_filter).clone())} on_change={on_filter_change} />
                                                if let Some(message) = &filter_error_text {
                                                    <span class="tp__target-favourites-editor__error">{ message.clone() }</span>
                                                }
                                            </div>
                                        }
                                    }) }
                                    <div class="tp__form-field tp__form-field__bool">
                                        <ToggleSwitch value={*draft_match_as_ascii} readonly={false} on_change={on_match_as_ascii_change} />
                                        <crate::app::components::FieldLabel
                                            label={translate.t("LABEL.MATCH_AS_ASCII")}
                                            field_id={"CONFIG_FAVOURITE.MATCH_AS_ASCII".to_string()}
                                            hint_key={Some("TARGET_FORM.FAVOURITES_MATCH_AS_ASCII".to_string())}
                                        />
                                    </div>
                                </div>
                            }}
                            actions={dialog_actions}
                            close_on_backdrop_click={false}
                            close_on_confirm={false}
                            on_confirm={handle_dialog_result}
                        />
                    };
                    if let Some(body) = window().and_then(|win| win.document()).and_then(|document| document.body()) {
                        create_portal(dialog, body.into())
                    } else {
                        dialog
                    }
                }}
            }
        </div>
    }
}

#[cfg(test)]
mod tests {
    use super::{cluster_from_value, favourite_error, upsert_favourite, FavouriteError};
    use shared::model::{ConfigFavouritesDto, PatternTemplate, TemplateValue, XtreamCluster};
    use std::sync::Arc;

    fn entry(group: &str, cluster: XtreamCluster) -> ConfigFavouritesDto {
        ConfigFavouritesDto {
            cluster,
            group: Arc::<str>::from(group),
            filter: "Group ~ \".*\"".to_string(),
            match_as_ascii: false,
            t_filter: None,
        }
    }

    #[test]
    fn favourite_error_rejects_blank_group_and_invalid_filter() {
        assert_eq!(favourite_error("", "Group ~ \".*\"", None), Some(FavouriteError::GroupEmpty));
        assert_eq!(favourite_error("   ", "Group ~ \".*\"", None), Some(FavouriteError::GroupEmpty));
        assert_eq!(favourite_error("Favourites", "", None).map(|_| ()), Some(()));
        assert!(matches!(
            favourite_error("Favourites", "Group ~ \"^(\"", None),
            Some(FavouriteError::FilterInvalid(_))
        ));
        assert_eq!(favourite_error("Favourites", "Group ~ \".*\"", None), None);
        assert_eq!(favourite_error(" Favourites ", "Group ~ \".*\"", None), None);
    }

    #[test]
    fn favourite_error_resolves_templates() {
        let templates = vec![PatternTemplate {
            name: "P".to_string(),
            value: TemplateValue::Single(".*".to_string()),
            placeholder: "!P!".to_string(),
        }];
        assert_eq!(favourite_error("Favourites", "Group ~ \"!P!\"", Some(&templates)), None);
    }

    #[test]
    fn cluster_values_round_trip_through_the_picker_ids() {
        for (cluster, value) in
            [(XtreamCluster::Live, "live"), (XtreamCluster::Video, "movie"), (XtreamCluster::Series, "series")]
        {
            assert_eq!(cluster.as_stream_type(), value);
            assert_eq!(cluster_from_value(value), Some(cluster));
        }
        assert_eq!(cluster_from_value("bogus"), None);
    }

    #[test]
    fn upsert_replaces_the_edited_entry_and_appends_new_ones() {
        let mut entries = vec![entry("A", XtreamCluster::Live)];
        upsert_favourite(&mut entries, None, entry("B", XtreamCluster::Series));
        assert_eq!(entries.len(), 2);
        upsert_favourite(&mut entries, Some(0), entry("C", XtreamCluster::Video));
        assert_eq!(entries[0].group.as_ref(), "C");
        upsert_favourite(&mut entries, Some(9), entry("D", XtreamCluster::Live));
        assert_eq!(entries.len(), 2);
    }
}
