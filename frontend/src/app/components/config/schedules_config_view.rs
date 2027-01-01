use crate::{
    app::{
        components::{
            config::{
                config_page::{ConfigForm, ConfigPage},
                config_view_context::ConfigViewContext,
                use_emit_config_form, HasFormData,
            },
            input::Input,
            select::Select,
            text_button::TextButton,
            Card, Checkbox, Chip, DropDownOption, DropDownSelection, IconButton, NoContent,
        },
        ConfigContext,
    },
    config_field_child, generate_form_reducer,
    hooks::use_service_context,
    html_if,
    i18n::use_translation,
    model::DialogResult,
    services::DialogService,
};
use cron::Schedule;
use shared::model::{permission::Permission, PluginTaskDto, ScheduleConfigDto, ScheduleTaskType, SchedulesConfigDto};
use std::{rc::Rc, str::FromStr};
use yew::{platform::spawn_local, prelude::*};

#[derive(Clone, PartialEq)]
struct PluginTaskOwner {
    id: String,
    name: String,
    tasks: Vec<PluginTaskDto>,
}

crate::app::components::define_table_columns! {
    enum ScheduleColumn {
        Actions => ("actions", "TABLE_COLUMNS.ACTIONS") {
            can_hide: false,
            content: false,
        },
        Schedule => ("schedule", "LABEL.SCHEDULE"),
        Type => ("type", "LABEL.TYPE"),
        Targets => ("targets", "LABEL.TARGETS"),
        EpgSources => ("epg_sources", "LABEL.EPG_SOURCES"),
    }
}

const LABEL_SCHEDULE: &str = "LABEL.SCHEDULE";
const LABEL_TARGETS: &str = "LABEL.TARGETS";
const LABEL_TYPE: &str = "LABEL.TYPE";
const LABEL_ALL_TARGETS: &str = "LABEL.ALL_TARGETS";
const LABEL_EPG_SOURCES: &str = "LABEL.EPG_SOURCES";
const LABEL_ALL_EPG_SOURCES: &str = "LABEL.ALL_EPG_SOURCES";
// The dropdown id of the "all" option. Named options carry the name prefix below, so a
// configurable name can never take this identity, whatever it contains.
const ALL_OPTION_ID: &str = "__all_options__";
const NAME_OPTION_ID_PREFIX: &str = "name:";

fn name_option_id(name: &str) -> String { format!("{NAME_OPTION_ID_PREFIX}{name}") }

fn schedule_columns(deletable: bool) -> Vec<crate::app::components::TableColumn> {
    let mut columns = ScheduleColumn::columns();
    for (kind, column) in ScheduleColumn::ALL.iter().zip(&mut columns) {
        if *kind == ScheduleColumn::Actions {
            column.available = deletable;
        }
    }
    columns
}

// The selection state carries names only: `None` (or empty) is "all", a stored schedule
// never carries the dropdown identity of the "all" option.
fn normalize_selection(selection: Option<Vec<String>>) -> Option<Vec<String>> {
    selection.filter(|names| !names.is_empty())
}

fn build_schedule_dto(
    schedule: String,
    task_type: ScheduleTaskType,
    targets: Option<Vec<String>>,
    epg_sources: Option<Vec<String>>,
    plugin: Option<String>,
    task: Option<String>,
    replace_target_contents: bool,
) -> ScheduleConfigDto {
    let targets = match task_type {
        ScheduleTaskType::PlaylistUpdate | ScheduleTaskType::EpgUpdate => normalize_selection(targets),
        ScheduleTaskType::LibraryScan
        | ScheduleTaskType::GeoIpUpdate
        | ScheduleTaskType::ImdbRatingsUpdate
        | ScheduleTaskType::PluginTask
        | ScheduleTaskType::AliasAccountCheck => None,
    };
    let epg_sources = match task_type {
        ScheduleTaskType::EpgUpdate => normalize_selection(epg_sources),
        ScheduleTaskType::PlaylistUpdate
        | ScheduleTaskType::LibraryScan
        | ScheduleTaskType::GeoIpUpdate
        | ScheduleTaskType::ImdbRatingsUpdate
        | ScheduleTaskType::PluginTask
        | ScheduleTaskType::AliasAccountCheck => None,
    };
    let (plugin, task) = match task_type {
        ScheduleTaskType::PluginTask => (plugin, task),
        ScheduleTaskType::PlaylistUpdate
        | ScheduleTaskType::LibraryScan
        | ScheduleTaskType::GeoIpUpdate
        | ScheduleTaskType::ImdbRatingsUpdate
        | ScheduleTaskType::EpgUpdate
        | ScheduleTaskType::AliasAccountCheck => (None, None),
    };
    let replace_target_contents = task_type == ScheduleTaskType::PlaylistUpdate && replace_target_contents;
    ScheduleConfigDto { schedule, task_type, targets, epg_sources, plugin, task, replace_target_contents }
}

// The names chosen after a click, `None` for "all". A name picked while "all" is active replaces it, and picking
// "all" drops the names.
fn next_selection(previous: Option<&[String]>, selection: DropDownSelection) -> Option<Vec<String>> {
    let ids = match selection {
        DropDownSelection::Empty => return None,
        DropDownSelection::Single(id) => vec![id],
        DropDownSelection::Multi(ids) => ids,
    };
    let was_all = previous.is_none_or(<[String]>::is_empty);
    let mut names = Vec::new();
    let mut has_all = false;
    for id in &ids {
        if id == ALL_OPTION_ID {
            has_all = true;
        } else if let Some(name) = id.strip_prefix(NAME_OPTION_ID_PREFIX) {
            names.push(name.to_string());
        }
    }
    if has_all && !was_all {
        return None;
    }
    (!names.is_empty()).then_some(names)
}

fn selection_handler(state: &UseStateHandle<Option<Vec<String>>>) -> Callback<(String, DropDownSelection)> {
    let state = state.clone();
    Callback::from(move |(_name, selection): (String, DropDownSelection)| {
        state.set(next_selection(state.as_deref(), selection));
    })
}

// Names a stored selection carries that the configuration no longer knows.
fn stale_names(selection: Option<&[String]>, available: &[String]) -> Vec<String> {
    selection
        .map(|names| names.iter().filter(|name| !available.contains(name)).cloned().collect::<Vec<String>>())
        .unwrap_or_default()
}

generate_form_reducer!(
    state: SchedulesConfigFormState { form: SchedulesConfigDto },
    action_name: SchedulesConfigFormAction,
    fields {
      Schedules => schedules: Option<Vec<ScheduleConfigDto>>,
    }
);

#[component]
pub fn SchedulesConfigView() -> Html {
    let translate = use_translation();
    let view_columns = use_memo((), |()| schedule_columns(false));
    let edit_columns = use_memo((), |()| schedule_columns(true));
    let services_ctx = use_service_context();
    let config_ctx = use_context::<ConfigContext>().expect("Config context not found");
    let config_view_ctx = use_context::<ConfigViewContext>().expect("ConfigViewContext not found");
    let dialog = use_context::<DialogService>().expect("Dialog service not found");
    let selected_targets = use_state(|| None::<Vec<String>>);
    let selected_epg_sources = use_state(|| None::<Vec<String>>);
    let selected_schedule = use_state(|| None::<String>);
    let selected_type = use_state(|| ScheduleTaskType::PlaylistUpdate);
    let selected_plugin = use_state(|| None::<String>);
    let selected_task = use_state(|| None::<String>);
    let replace_target_contents = use_state(|| false);
    let plugin_tasks = use_state(Vec::<PluginTaskOwner>::new);
    let editing_index = use_state(|| None::<usize>);

    let all_targets = use_memo(config_ctx.config.clone(), move |config| {
        config
            .as_ref()
            .map(|c| &c.sources.sources)
            .into_iter()
            .flat_map(|sources| sources.iter())
            .flat_map(|s| s.targets.iter())
            .map(|t| t.name.clone())
            .collect::<Vec<String>>()
    });

    let all_targets_label = translate.t(LABEL_ALL_TARGETS);
    let target_options = use_memo(
        ((*selected_targets).clone(), all_targets.clone(), all_targets_label.clone()),
        move |(selected, all_targets, all_targets_label)| {
            let all_targets_selected = selected.as_ref().is_none_or(Vec::is_empty);
            std::iter::once(DropDownOption {
                id: ALL_OPTION_ID.to_string(),
                label: html! { all_targets_label.clone() },
                selected: all_targets_selected,
            })
            .chain(all_targets.iter().map(|t| DropDownOption {
                id: name_option_id(t),
                label: html! { t.clone() },
                selected:
                    selected.as_ref().is_some_and(|targets| targets.iter().any(|selected_target| selected_target == t)),
            }))
            .collect::<Vec<DropDownOption>>()
        },
    );

    let all_epg_sources = use_memo(config_ctx.config.clone(), move |config| {
        config
            .as_ref()
            .and_then(|c| c.sources.epg_sources.as_ref())
            .map(|sources| sources.iter().map(|s| s.name.clone()).collect::<Vec<String>>())
            .unwrap_or_default()
    });

    let all_epg_sources_label = translate.t(LABEL_ALL_EPG_SOURCES);
    let epg_options = use_memo(
        ((*selected_epg_sources).clone(), all_epg_sources.clone(), all_epg_sources_label.clone()),
        move |(selected, all_epg_sources, all_epg_sources_label)| {
            let stale = stale_names(selected.as_deref(), all_epg_sources.as_slice());
            let all_epg_sources_selected = selected.as_ref().is_none_or(Vec::is_empty);
            let mut options = std::iter::once(DropDownOption {
                id: ALL_OPTION_ID.to_string(),
                label: html! { all_epg_sources_label.clone() },
                selected: all_epg_sources_selected,
            })
            .chain(all_epg_sources.iter().map(|name| DropDownOption {
                id: name_option_id(name),
                label: html! { name.clone() },
                selected: selected.as_ref().is_some_and(|names| names.iter().any(|chosen| chosen == name)),
            }))
            .collect::<Vec<DropDownOption>>();
            // A stored name without a source stays visible and checked until the user drops it.
            for name in stale {
                options.push(DropDownOption { id: name_option_id(&name), label: html! { name }, selected: true });
            }
            options
        },
    );

    let form_state: UseReducerHandle<SchedulesConfigFormState> =
        use_reducer(|| SchedulesConfigFormState { form: SchedulesConfigDto::default(), modified: false });

    {
        use_emit_config_form(&form_state, config_view_ctx.on_form_change.clone(), ConfigForm::Schedules);
    }

    {
        let form_state = form_state.clone();
        let editing_index = editing_index.clone();
        let selected_schedule = selected_schedule.clone();
        let selected_targets = selected_targets.clone();
        let selected_epg_sources = selected_epg_sources.clone();
        let selected_type = selected_type.clone();
        let selected_plugin = selected_plugin.clone();
        let selected_task = selected_task.clone();
        let replace_target_contents = replace_target_contents.clone();
        let config = config_ctx.config.as_ref().map(|c| c.config.clone());
        use_effect_with((config, *config_view_ctx.edit_mode), move |(cfg, _mode)| {
            if let Some(conf) = cfg {
                let schedules_config = SchedulesConfigDto::from(conf);
                form_state.dispatch(SchedulesConfigFormAction::SetAll(schedules_config.clone()));
            } else {
                form_state.dispatch(SchedulesConfigFormAction::SetAll(SchedulesConfigDto::default()));
            }
            editing_index.set(None);
            selected_schedule.set(None);
            selected_targets.set(None);
            selected_epg_sources.set(None);
            selected_type.set(ScheduleTaskType::PlaylistUpdate);
            selected_plugin.set(None);
            selected_task.set(None);
            replace_target_contents.set(false);
            || ()
        });
    }

    {
        let plugin_tasks = plugin_tasks.clone();
        let plugins_svc = services_ctx.plugins.clone();
        use_effect_with(*config_view_ctx.edit_mode, move |edit_mode| {
            if *edit_mode {
                let plugin_tasks = plugin_tasks.clone();
                let plugins_svc = plugins_svc.clone();
                spawn_local(async move {
                    let Ok(summaries) = plugins_svc.list().await else {
                        return;
                    };
                    let mut owners = Vec::new();
                    for summary in summaries {
                        if let Ok(tasks) = plugins_svc.get_tasks(&summary.id).await {
                            if !tasks.is_empty() {
                                owners.push(PluginTaskOwner { id: summary.id, name: summary.name, tasks });
                            }
                        }
                    }
                    plugin_tasks.set(owners);
                });
            }
            || ()
        });
    }

    let handle_schedule_selection = {
        let set_selected_schedule = selected_schedule.clone();
        Callback::from(move |text: String| {
            let trimmed = text.trim().to_string();
            if trimmed.is_empty() {
                set_selected_schedule.set(None);
            } else {
                set_selected_schedule.set(Some(trimmed));
            }
        })
    };

    let handle_target_selection = selection_handler(&selected_targets);
    let handle_epg_source_selection = selection_handler(&selected_epg_sources);

    // Without the right to read a list it arrives empty, which says nothing about the stored names.
    let auth = &services_ctx.auth;
    let can_read_epg_sources = auth.has_permission(Permission::SourceRead);
    let can_read_targets = can_read_epg_sources
        || auth.has_any_permissions(
            Permission::UserRead | Permission::UserWrite | Permission::PlaylistRead | Permission::PlaylistWrite,
        );
    let stale_targets = can_read_targets
        && matches!(*selected_type, ScheduleTaskType::PlaylistUpdate | ScheduleTaskType::EpgUpdate)
        && !stale_names(selected_targets.as_deref(), &all_targets).is_empty();
    let stale_epg_sources = can_read_epg_sources
        && *selected_type == ScheduleTaskType::EpgUpdate
        && !stale_names(selected_epg_sources.as_deref(), &all_epg_sources).is_empty();
    let handle_add_schedule = {
        let services = services_ctx.clone();
        let translate = translate.clone();
        let form_state = form_state.clone();
        let set_selected_targets = selected_targets.clone();
        let set_selected_epg_sources = selected_epg_sources.clone();
        let set_selected_schedule = selected_schedule.clone();
        let selected_type = selected_type.clone();
        let selected_plugin = selected_plugin.clone();
        let selected_task = selected_task.clone();
        let replace_target_contents = replace_target_contents.clone();
        let editing_index = editing_index.clone();
        Callback::from(move |_| {
            if stale_targets || stale_epg_sources {
                services.toastr.warning(translate.t("MESSAGES.CONFIG_CHANGED"));
                return;
            }
            if let Some(schedule) = (*set_selected_schedule).as_ref() {
                let task_type = *selected_type;
                let (plugin, task) = if task_type == ScheduleTaskType::PluginTask {
                    let (Some(plugin), Some(task)) = ((*selected_plugin).clone(), (*selected_task).clone()) else {
                        services.toastr.warning(translate.t("MESSAGES.PLUGIN_TASK_NOT_SET"));
                        return;
                    };
                    (Some(plugin), Some(task))
                } else {
                    (None, None)
                };
                match Schedule::from_str(schedule) {
                    Ok(_) => {
                        let mut new_schedules = form_state.data().schedules.clone().unwrap_or_default();
                        let edited_index = *editing_index;
                        let dto = build_schedule_dto(
                            schedule.clone(),
                            task_type,
                            (*set_selected_targets).clone(),
                            (*set_selected_epg_sources).clone(),
                            plugin,
                            task,
                            *replace_target_contents,
                        );

                        let exists = new_schedules.iter().enumerate().any(|(idx, s)| {
                            Some(idx) != edited_index
                                && s.schedule == dto.schedule
                                && s.task_type == dto.task_type
                                && s.targets.as_deref() == dto.targets.as_deref()
                                && s.epg_sources.as_deref() == dto.epg_sources.as_deref()
                                && s.plugin == dto.plugin
                                && s.task == dto.task
                                && s.replace_target_contents == dto.replace_target_contents
                        });
                        if exists {
                            services.toastr.warning(translate.t("MESSAGES.SCHEDULE_EXISTS"));
                        } else {
                            if let Some(idx) = edited_index {
                                if idx < new_schedules.len() {
                                    new_schedules[idx] = dto;
                                } else {
                                    new_schedules.push(dto);
                                }
                            } else {
                                new_schedules.push(dto);
                            }
                            form_state.dispatch(SchedulesConfigFormAction::Schedules(Some(new_schedules)));
                            editing_index.set(None);
                            set_selected_schedule.set(None);
                            set_selected_targets.set(None);
                            set_selected_epg_sources.set(None);
                            selected_plugin.set(None);
                            selected_task.set(None);
                            replace_target_contents.set(false);
                        }
                    }
                    Err(err) => {
                        services.toastr.error(err.to_string());
                    }
                }
            } else {
                services.toastr.warning(translate.t("MESSAGES.SCHEDULE_NOT_SET"));
            }
        })
    };

    let handle_remove = {
        let form_state = form_state.clone();
        let dialog = dialog.clone();
        let translator = translate.clone();
        Callback::from(move |target_index: usize| {
            let form_state = form_state.clone();
            let dialog = dialog.clone();
            let translator = translator.clone();
            spawn_local(async move {
                if dialog.confirm(&translator.t("MESSAGES.CONFIRM_DELETE")).await != DialogResult::Ok {
                    return;
                }
                if let Some(schedules) = form_state.data().schedules.as_ref() {
                    let new_schedules: Vec<ScheduleConfigDto> = schedules
                        .iter()
                        .enumerate()
                        .filter(|(idx, _)| *idx != target_index)
                        .map(|(_, schedule)| schedule.clone())
                        .collect();
                    if new_schedules.is_empty() {
                        form_state.dispatch(SchedulesConfigFormAction::Schedules(None));
                    } else {
                        form_state.dispatch(SchedulesConfigFormAction::Schedules(Some(new_schedules)));
                    }
                }
            });
        })
    };

    let handle_edit = {
        let editing_index = editing_index.clone();
        let selected_schedule = selected_schedule.clone();
        let selected_targets = selected_targets.clone();
        let selected_epg_sources = selected_epg_sources.clone();
        let selected_type = selected_type.clone();
        let selected_plugin = selected_plugin.clone();
        let selected_task = selected_task.clone();
        let replace_target_contents = replace_target_contents.clone();
        let form_state = form_state.clone();
        Callback::from(move |target_index: usize| {
            if let Some(entry) = form_state.data().schedules.as_ref().and_then(|schedules| schedules.get(target_index))
            {
                editing_index.set(Some(target_index));
                selected_schedule.set(Some(entry.schedule.clone()));
                selected_type.set(entry.task_type);
                selected_targets.set(
                    if matches!(entry.task_type, ScheduleTaskType::PlaylistUpdate | ScheduleTaskType::EpgUpdate) {
                        entry.targets.clone()
                    } else {
                        None
                    },
                );
                selected_epg_sources.set(if entry.task_type == ScheduleTaskType::EpgUpdate {
                    entry.epg_sources.clone()
                } else {
                    None
                });
                replace_target_contents
                    .set(entry.task_type == ScheduleTaskType::PlaylistUpdate && entry.replace_target_contents);
                if entry.task_type == ScheduleTaskType::PluginTask {
                    selected_plugin.set(entry.plugin.clone());
                    selected_task.set(entry.task.clone());
                } else {
                    selected_plugin.set(None);
                    selected_task.set(None);
                }
            }
        })
    };

    let handle_cancel_edit = {
        let editing_index = editing_index.clone();
        let selected_schedule = selected_schedule.clone();
        let selected_targets = selected_targets.clone();
        let selected_epg_sources = selected_epg_sources.clone();
        let selected_type = selected_type.clone();
        let selected_plugin = selected_plugin.clone();
        let selected_task = selected_task.clone();
        let replace_target_contents = replace_target_contents.clone();
        Callback::from(move |_| {
            editing_index.set(None);
            selected_schedule.set(None);
            selected_targets.set(None);
            selected_epg_sources.set(None);
            selected_type.set(ScheduleTaskType::PlaylistUpdate);
            selected_plugin.set(None);
            selected_task.set(None);
            replace_target_contents.set(false);
        })
    };

    let render_view_mode = |deletable: bool| match form_state.data().schedules.as_ref() {
        Some(_) => {
            let is_editing = editing_index.is_some();
            let form_state = form_state.clone();
            let translator = translate.clone();
            let handle_remove = handle_remove.clone();
            let handle_edit = handle_edit.clone();
            let render = Callback::from(move |visible: Rc<Vec<usize>>| {
                html! {
                    <table class="tp__config-view__table tp__table__table">
                        <thead><tr>{for visible.iter().filter_map(|&index| ScheduleColumn::from_index(index)).map(|column| html! {
                            <th key={column.id()} data-column-id={column.id()}>
                                if column != ScheduleColumn::Actions { {translator.t(column.header_label())} }
                            </th>
                        })}</tr></thead>
                        <tbody>{for form_state.data().schedules.iter().flatten().enumerate().map(|(index, entry)| html! {
                            <tr key={index}>{for visible.iter().filter_map(|&index| ScheduleColumn::from_index(index)).map(|column| {
                                let content = match column {
                                    ScheduleColumn::Actions if !is_editing => {
                                        let handle_remove = handle_remove.clone();
                                        let handle_edit = handle_edit.clone();
                                        html! {<div class="tp__inline-toolbar">
                                            <IconButton class="tp__schedules-config-view__edit-btn" name="EditSchedule" icon="Edit"
                                                onclick={Callback::from(move |_| handle_edit.emit(index))}/>
                                            <IconButton class="tp__schedules-config-view__delete-btn" name="RemoveSchedule" icon="Delete"
                                                onclick={Callback::from(move |_| handle_remove.emit(index))}/>
                                        </div>}
                                    }
                                    ScheduleColumn::Schedule => html! {&entry.schedule},
                                    ScheduleColumn::Type => html! {
                                        <div class="tp__config-view__tags">
                                            <span>{translator.t(match entry.task_type {
                                                ScheduleTaskType::PlaylistUpdate => "LABEL.PLAYLIST_UPDATE",
                                                ScheduleTaskType::LibraryScan => "LABEL.LIBRARY",
                                                ScheduleTaskType::GeoIpUpdate => "LABEL.GEOIP",
                                                ScheduleTaskType::ImdbRatingsUpdate => "LABEL.IMDB",
                                                ScheduleTaskType::PluginTask => "LABEL.PLUGIN_TASK",
                                                ScheduleTaskType::EpgUpdate => "LABEL.EPG_UPDATE",
                                                ScheduleTaskType::AliasAccountCheck => "LABEL.ALIAS_ACCOUNT_CHECK",
                                            })}</span>
                                            {html_if!(
                                                entry.task_type == ScheduleTaskType::PlaylistUpdate
                                                    && entry.replace_target_contents,
                                                { <Chip label={translator.t("MESSAGES.PLAYLIST_UPDATE.REPLACE_TARGET_CONTENTS")} /> }
                                            )}
                                        </div>
                                    },
                                    ScheduleColumn::Targets => if entry.task_type == ScheduleTaskType::PluginTask {
                                        let label = match (entry.plugin.as_deref(), entry.task.as_deref()) {
                                            (Some(plugin), Some(task)) => format!("{plugin} / {task}"),
                                            (Some(plugin), None) => plugin.to_owned(),
                                            _ => String::new(),
                                        };
                                        html! {<div class="tp__config-view__tags">
                                            {if label.is_empty() { html! {} } else { html! { <Chip label={label}/> } }}
                                        </div>}
                                    } else {
                                        html! {<div class="tp__config-view__tags">
                                            {match entry.targets.as_ref() {
                                                Some(targets) if !targets.is_empty() => html! {
                                                    for t in targets.iter() { <Chip label={t.clone()}/> }
                                                },
                                                _ => html! {<Chip label={translator.t(LABEL_ALL_TARGETS)}/>},
                                            }}
                                        </div>}
                                    },
                                    ScheduleColumn::EpgSources => if entry.task_type == ScheduleTaskType::EpgUpdate {
                                        html! {<div class="tp__config-view__tags">
                                            {match entry.epg_sources.as_ref() {
                                                Some(sources) if !sources.is_empty() => html! {
                                                    for s in sources.iter() { <Chip label={s.clone()}/> }
                                                },
                                                _ => html! {<Chip label={translator.t(LABEL_ALL_EPG_SOURCES)}/>},
                                            }}
                                        </div>}
                                    } else {
                                        html! {}
                                    },
                                    _ => html! {},
                                };
                                html! {<td key={column.id()} data-column-id={column.id()}>{content}</td>}
                            })}</tr>
                        })}</tbody>
                    </table>
                }
            });
            html! {
                <Card class="tp__config-view__card">
                    <div class="tp__schedules-config-view__schedule">
                        <crate::app::components::LayoutTable table_id="config.schedules"
                            columns={if deletable { edit_columns.clone() } else { view_columns.clone() }} {render}/>
                    </div>
                </Card>
            }
        }
        None => html! {
            <NoContent
                text={translate.t("MESSAGES.EMPTY_STATE.SCHEDULES_TITLE")}
                hint={translate.t("MESSAGES.EMPTY_STATE.SCHEDULES_HINT")}
            />
        },
    };

    let render_edit_mode = || {
        let set_selected_type = selected_type.clone();
        let is_editing = editing_index.is_some();
        let mut type_options = vec![
            DropDownOption {
                id: "PlaylistUpdate".to_string(),
                label: html! { translate.t("LABEL.PLAYLIST_UPDATE") },
                selected: *selected_type == ScheduleTaskType::PlaylistUpdate,
            },
            DropDownOption {
                id: "LibraryScan".to_string(),
                label: html! { translate.t("LABEL.LIBRARY") },
                selected: *selected_type == ScheduleTaskType::LibraryScan,
            },
            DropDownOption {
                id: "GeoIpUpdate".to_string(),
                label: html! { translate.t("LABEL.GEOIP") },
                selected: *selected_type == ScheduleTaskType::GeoIpUpdate,
            },
            DropDownOption {
                id: "ImdbRatingsUpdate".to_string(),
                label: html! { translate.t("LABEL.IMDB") },
                selected: *selected_type == ScheduleTaskType::ImdbRatingsUpdate,
            },
            DropDownOption {
                id: "EpgUpdate".to_string(),
                label: html! { translate.t("LABEL.EPG_UPDATE") },
                selected: *selected_type == ScheduleTaskType::EpgUpdate,
            },
            DropDownOption {
                id: "AliasAccountCheck".to_string(),
                label: html! { translate.t("LABEL.ALIAS_ACCOUNT_CHECK") },
                selected: *selected_type == ScheduleTaskType::AliasAccountCheck,
            },
        ];
        if !plugin_tasks.is_empty() || *selected_type == ScheduleTaskType::PluginTask {
            type_options.push(DropDownOption {
                id: "PluginTask".to_string(),
                label: html! { translate.t("LABEL.PLUGIN_TASK") },
                selected: *selected_type == ScheduleTaskType::PluginTask,
            });
        }
        let types = Rc::new(type_options);

        let mut plugin_options: Vec<DropDownOption> = plugin_tasks
            .iter()
            .map(|owner| DropDownOption {
                id: owner.id.clone(),
                label: html! { owner.name.clone() },
                selected: selected_plugin.as_deref() == Some(owner.id.as_str()),
            })
            .collect();
        if let Some(pid) = (*selected_plugin).as_ref() {
            if !plugin_options.iter().any(|opt| opt.id == *pid) {
                plugin_options.push(DropDownOption { id: pid.clone(), label: html! { pid.clone() }, selected: true });
            }
        }
        let plugin_options = Rc::new(plugin_options);

        let tasks_for_plugin = selected_plugin
            .as_deref()
            .and_then(|pid| plugin_tasks.iter().find(|owner| owner.id == pid))
            .map(|owner| owner.tasks.as_slice())
            .unwrap_or(&[]);
        let mut task_options: Vec<DropDownOption> = tasks_for_plugin
            .iter()
            .map(|task| DropDownOption {
                id: task.id.clone(),
                label: html! { format!("{} ({})", task.title, task.id) },
                selected: selected_task.as_deref() == Some(task.id.as_str()),
            })
            .collect();
        if let Some(tid) = (*selected_task).as_ref() {
            if !task_options.iter().any(|opt| opt.id == *tid) {
                task_options.push(DropDownOption { id: tid.clone(), label: html! { tid.clone() }, selected: true });
            }
        }
        let task_options = Rc::new(task_options);

        let on_select_type = {
            let set_selected_type = set_selected_type.clone();
            let plugin_tasks = plugin_tasks.clone();
            let selected_plugin = selected_plugin.clone();
            let selected_task = selected_task.clone();
            let selected_epg_sources = selected_epg_sources.clone();
            let selected_schedule = selected_schedule.clone();
            let replace_target_contents = replace_target_contents.clone();
            Callback::from(move |(_name, selections): (String, DropDownSelection)| {
                if let DropDownSelection::Single(option) = selections {
                    match option.as_str() {
                        "PlaylistUpdate" => set_selected_type.set(ScheduleTaskType::PlaylistUpdate),
                        "LibraryScan" => set_selected_type.set(ScheduleTaskType::LibraryScan),
                        "GeoIpUpdate" => set_selected_type.set(ScheduleTaskType::GeoIpUpdate),
                        "ImdbRatingsUpdate" => set_selected_type.set(ScheduleTaskType::ImdbRatingsUpdate),
                        "EpgUpdate" => set_selected_type.set(ScheduleTaskType::EpgUpdate),
                        "AliasAccountCheck" => set_selected_type.set(ScheduleTaskType::AliasAccountCheck),
                        "PluginTask" => {
                            set_selected_type.set(ScheduleTaskType::PluginTask);
                            if selected_plugin.is_none() {
                                if let Some(first_owner) = plugin_tasks.first() {
                                    selected_plugin.set(Some(first_owner.id.clone()));
                                    if let Some(first_task) = first_owner.tasks.first() {
                                        selected_task.set(Some(first_task.id.clone()));
                                        if selected_schedule.is_none() && !is_editing {
                                            if let Some(default_cron) = first_task.default_schedule.as_ref() {
                                                selected_schedule.set(Some(default_cron.clone()));
                                            }
                                        }
                                    }
                                }
                            }
                        }
                        _ => {}
                    }
                    if option != "EpgUpdate" {
                        selected_epg_sources.set(None);
                    }
                    if option != "PlaylistUpdate" {
                        replace_target_contents.set(false);
                    }
                }
            })
        };

        let on_select_plugin = {
            let plugin_tasks = plugin_tasks.clone();
            let selected_plugin = selected_plugin.clone();
            let selected_task = selected_task.clone();
            let selected_schedule = selected_schedule.clone();
            Callback::from(move |(_name, selections): (String, DropDownSelection)| {
                if let DropDownSelection::Single(pid) = selections {
                    selected_plugin.set(Some(pid.clone()));
                    let next_task =
                        plugin_tasks.iter().find(|owner| owner.id == pid).and_then(|owner| owner.tasks.first());
                    selected_task.set(next_task.map(|t| t.id.clone()));
                    if selected_schedule.is_none() && !is_editing {
                        if let Some(default_cron) = next_task.and_then(|t| t.default_schedule.as_ref()) {
                            selected_schedule.set(Some(default_cron.clone()));
                        }
                    }
                }
            })
        };

        let on_select_task = {
            let plugin_tasks = plugin_tasks.clone();
            let selected_plugin = selected_plugin.clone();
            let selected_task = selected_task.clone();
            let selected_schedule = selected_schedule.clone();
            Callback::from(move |(_name, selections): (String, DropDownSelection)| {
                if let DropDownSelection::Single(tid) = selections {
                    selected_task.set(Some(tid.clone()));
                    if selected_schedule.is_none() && !is_editing {
                        if let Some(default_cron) = selected_plugin
                            .as_deref()
                            .and_then(|pid| plugin_tasks.iter().find(|owner| owner.id == pid))
                            .and_then(|owner| owner.tasks.iter().find(|task| task.id == tid))
                            .and_then(|task| task.default_schedule.as_ref())
                        {
                            selected_schedule.set(Some(default_cron.clone()));
                        }
                    }
                }
            })
        };

        html! {
            <div class="tp__schedules-config-view__editor">
            {config_field_child!(translate.t(LABEL_SCHEDULE), "SCHEDULES_CONFIG.SCHEDULE", {
                html!{ <Input name="schedule" value={(*selected_schedule).as_ref().map_or_else(String::new, ToString::to_string)} on_change={handle_schedule_selection} /> }
            })}
            {config_field_child!(translate.t(LABEL_TYPE), "SCHEDULES_CONFIG.TYPE", {
                 html!{ <Select name="type" aria_label={Some(translate.t(LABEL_TYPE))}
                      on_select={on_select_type}
                      options={types}
                  />
             }})}
            {html_if!(matches!(*selected_type, ScheduleTaskType::PlaylistUpdate | ScheduleTaskType::EpgUpdate), {
                config_field_child!(translate.t(LABEL_TARGETS), "SCHEDULES_CONFIG.TARGETS", {
                    html!{ <Select name="target" aria_label={Some(translate.t(LABEL_TARGETS))}
                        multi_select={true}
                        on_select={handle_target_selection}
                        options={target_options.clone()}
                    />
                }})
            })}
            {html_if!(*selected_type == ScheduleTaskType::PlaylistUpdate, {
                config_field_child!(
                    translate.t("MESSAGES.PLAYLIST_UPDATE.REPLACE_TARGET_CONTENTS"),
                    "SCHEDULES_CONFIG.REPLACE_TARGET_CONTENTS",
                    {
                        let replace_target_contents_state = replace_target_contents.clone();
                        let on_change = Callback::from(move |event: Event| {
                            if let Some(target) = event.target_dyn_into::<web_sys::HtmlInputElement>() {
                                replace_target_contents_state.set(target.checked());
                            }
                        });
                        html! {
                            <Checkbox
                                checked={*replace_target_contents}
                                aria_label={Some(translate.t("MESSAGES.PLAYLIST_UPDATE.REPLACE_TARGET_CONTENTS"))}
                                onchange={on_change}
                            />
                        }
                    }
                )
            })}
            {html_if!(*selected_type == ScheduleTaskType::EpgUpdate, {
                <>
                    {config_field_child!(translate.t(LABEL_EPG_SOURCES), "SCHEDULES_CONFIG.EPG_SOURCES", {
                        html!{ <Select name="epg_source" aria_label={Some(translate.t(LABEL_EPG_SOURCES))}
                            multi_select={true}
                            on_select={handle_epg_source_selection}
                            options={epg_options.clone()}
                        /> }
                    })}
                    {html_if!(can_read_epg_sources && all_epg_sources.is_empty(), {
                        <p>{translate.t("LABEL.EPG_SOURCES_EMPTY_HINT")}</p>
                    })}
                </>
            })}
            {html_if!(*selected_type == ScheduleTaskType::PluginTask, {
                <>
                    {config_field_child!(translate.t("LABEL.PLUGIN"), "SCHEDULES_CONFIG.PLUGIN", {
                        html!{ <Select name="schedule_plugin" aria_label={Some(translate.t("LABEL.PLUGIN"))}
                            on_select={on_select_plugin}
                            options={plugin_options}
                        /> }
                    })}
                    {config_field_child!(translate.t("LABEL.PLUGIN_TASK"), "SCHEDULES_CONFIG.PLUGIN_TASK", {
                        html!{ <Select name="schedule_plugin_task" aria_label={Some(translate.t("LABEL.PLUGIN_TASK"))}
                            on_select={on_select_task}
                            options={task_options}
                        /> }
                    })}
                </>
            })}
            { html_if!(stale_targets || stale_epg_sources, {
                <p role="alert">{ translate.t("MESSAGES.CONFIG_CHANGED") }</p>
            }) }
            { if is_editing {
                html! {
                    <div class="tp__form-page__toolbar">
                        <TextButton
                            class="secondary"
                            name="CancelScheduleEdit"
                            icon="Cancel"
                            title={translate.t("LABEL.CANCEL")}
                            onclick={handle_cancel_edit.clone()}
                        />
                        <TextButton
                            class="primary"
                            name="SubmitScheduleEdit"
                            icon="Accept"
                            title={translate.t("LABEL.SUBMIT")}
                            onclick={handle_add_schedule.clone()}
                        />
                    </div>
                }
            } else {
                let handle_add_schedule_click = {
                    let handle_add_schedule = handle_add_schedule.clone();
                    Callback::from(move |(name, _event)| handle_add_schedule.emit(name))
                };
                html! {
                        <IconButton
                            name="AddSchedule"
                            icon="ScheduleAdd"
                            class="primary"
                            onclick={handle_add_schedule_click}
                        />
                }
            }}
            </div>
        }
    };

    html! {
    <div class="tp__schedules-config-view tp__config-view-page">
        <div class="tp__config-view-page__title">{translate.t(ConfigPage::Schedules.title_key())}</div>
        <div class="tp__schedules-config-view__body">
        { if *config_view_ctx.edit_mode { render_edit_mode() } else { html!{} } }
        { render_view_mode(*config_view_ctx.edit_mode) }
        </div>
     <div class="tp__schedules-config-view__footer">
        <svg class="tp__schedules-help-img" focusable="false" aria-hidden="true" viewBox="0 0 120 30"><path d="m 54.272427,0.5747185 0.02871,0.7255 -0.645988,-0.2615234 -0.108992,0.3271567 0.677887,0.1787243 -0.457242,0.6053405 0.287638,0.1762001 0.377489,-0.6255353 0.363135,0.6300793 L 55.0827,2.1549654 54.635028,1.5445761 55.3177,1.3658518 55.208707,1.0437439 l -0.638542,0.251426 0.03137,-0.7204514 z m 8.921531,0 0.02871,0.7255 -0.645987,-0.2615234 -0.108992,0.3271567 0.677886,0.1787243 -0.457243,0.6053405 0.287639,0.1762001 0.377488,-0.6255353 0.363137,0.6300793 0.287634,-0.1756953 -0.447668,-0.6103893 0.682673,-0.1787243 -0.108994,-0.3221079 -0.638545,0.251426 0.03138,-0.7204514 z m 8.921526,0 0.02872,0.7255 L 71.498218,1.0386951 71.389224,1.3658518 72.06711,1.5445761 71.609873,2.1499166 71.897507,2.3261167 72.274999,1.7005814 72.63813,2.3306607 72.92577,2.1549654 72.478097,1.5445761 73.16077,1.3658518 73.051775,1.0437439 72.41323,1.2951699 72.44461,0.5747185 Z m 8.921531,0 0.02872,0.7255 -0.645986,-0.2615234 -0.108994,0.3271567 0.677886,0.1787243 -0.457243,0.6053405 0.28764,0.1762001 0.377488,-0.6255353 0.363137,0.6300793 0.287634,-0.1756953 -0.447667,-0.6103893 0.682672,-0.1787243 -0.108995,-0.3221079 -0.638544,0.251426 0.03138,-0.7204514 z M 18.714978,0.85088306 C 18.323122,0.85941045 18.03431,1.0005694 17.848345,1.2734603 17.65638,1.555154 17.560176,1.9799877 17.560176,2.5482601 c 0,0.5536178 0.09827,0.975372 0.29508,1.2652073 0.196808,0.2882067 0.491652,0.4321698 0.883646,0.4321698 0.391995,0 0.687869,-0.1448595 0.8879,-0.4346943 0.201643,-0.2914634 0.302523,-0.7123218 0.302523,-1.2626828 0,-0.5633875 -0.0962,-0.986934 -0.288168,-1.2702559 -0.190351,-0.28495037 -0.486225,-0.42712114 -0.887899,-0.42712114 -0.01286,0 -0.02563,-2.74e-4 -0.03828,0 z m 8.921527,0 c -0.391847,0.008527 -0.680667,0.14968634 -0.866631,0.42257724 -0.191965,0.2816937 -0.288169,0.7065274 -0.288169,1.2747998 0,0.5536178 0.09827,0.975372 0.29508,1.2652073 0.196804,0.2882067 0.491663,0.4321698 0.883645,0.4321698 0.391994,0 0.687871,-0.1448595 0.8879,-0.4346943 0.201646,-0.2914634 0.302524,-0.7123218 0.302524,-1.2626828 0,-0.5633875 -0.0962,-0.986934 -0.288166,-1.2702559 -0.190352,-0.28495037 -0.486226,-0.42712114 -0.8879,-0.42712114 -0.01286,0 -0.02564,-2.74e-4 -0.03828,0 z m 8.903452,0 c -0.195279,0.004198 -0.369359,0.0403707 -0.522105,0.10753754 -0.162928,0.0716446 -0.28928,0.1721549 -0.379618,0.3024179 -0.08872,0.130263 -0.13345,0.2756268 -0.13345,0.435199 0,0.182368 0.05512,0.3440251 0.16482,0.4856861 0.109689,0.1416614 0.254769,0.2347258 0.435442,0.2786889 v 0.00958 c -0.198415,0.034194 -0.36117,0.1254658 -0.488609,0.2736402 -0.127439,0.1465454 -0.191405,0.3246105 -0.191405,0.5346584 0,0.3028615 0.102439,0.5398887 0.30731,0.7108587 0.206481,0.1709703 0.491959,0.2564749 0.85653,0.2564749 0.372636,0 0.659161,-0.087297 0.859187,-0.2615236 0.201644,-0.1742269 0.302526,-0.4107488 0.302526,-0.7103537 0,-0.2165608 -0.06292,-0.3964181 -0.188745,-0.5397074 C 37.437626,2.589133 37.270711,2.4991484 37.061002,2.4649546 v -0.00958 c 0.180671,-0.035823 0.326262,-0.124407 0.437568,-0.2660671 0.111314,-0.1416614 0.166946,-0.3047191 0.166946,-0.4887153 0,-0.1644571 -0.04315,-0.3111082 -0.130261,-0.4397429 -0.08712,-0.1286347 -0.212948,-0.2287537 -0.377488,-0.30039832 -0.164542,-0.0732729 -0.357463,-0.109557 -0.578464,-0.109557 -0.01321,0 -0.02632,-2.7917e-4 -0.03934,-1.2e-7 z m 5.989336,0 c -0.31295,0 -0.565145,0.081024 -0.757108,0.24385284 -0.191962,0.1612004 -0.304285,0.3805334 -0.336552,0.6573422 l 0.445546,0.0414 c 0.02096,-0.1839965 0.08753,-0.3266721 0.200442,-0.427626 0.114538,-0.1025819 0.263772,-0.1534808 0.447672,-0.1534808 0.206482,0 0.365606,0.048715 0.476912,0.1464126 0.111302,0.097698 0.166947,0.2367886 0.166947,0.4175286 0,0.1416615 -0.05667,0.2892082 -0.169606,0.4422671 C 42.890633,2.3716389 42.70603,2.5514947 42.449541,2.7582871 42.162399,2.989504 41.935168,3.1955095 41.7674,3.3762495 41.601245,3.555361 41.478524,3.7334248 41.399481,3.910908 v 0.2857572 h 2.274511 V 3.8402253 h -1.749748 c 0.05323,-0.1188645 0.143707,-0.2411582 0.271156,-0.3665363 0.129051,-0.1270066 0.359933,-0.3236602 0.692241,-0.5906993 0.243587,-0.1953945 0.426623,-0.3858895 0.549222,-0.5715142 0.1226,-0.1872532 0.18396,-0.3746686 0.18396,-0.5619218 0,-0.2865785 -0.0962,-0.5080948 -0.288168,-0.6644104 C 43.140689,0.9288277 42.872892,0.85088306 42.529293,0.85088306 Z m 2.950272,0 c -0.391855,0.008527 -0.680669,0.14968634 -0.866634,0.42257724 -0.191963,0.2816937 -0.288168,0.7065274 -0.288168,1.2747998 0,0.5536178 0.09827,0.975372 0.295079,1.2652073 0.196833,0.2882067 0.491653,0.4321698 0.883648,0.4321698 0.391994,0 0.687868,-0.1448595 0.887899,-0.4346943 0.201644,-0.2914634 0.302524,-0.7123218 0.302524,-1.2626828 0,-0.5633875 -0.0962,-0.986934 -0.288169,-1.2702559 -0.190351,-0.28495037 -0.486226,-0.42712114 -0.8879,-0.42712114 -0.01285,0 -0.02563,-2.74e-4 -0.03828,0 z M 36.579303,1.1780397 c 0.204869,0 0.361389,0.046531 0.469467,0.1393443 0.109726,0.091183 0.16429,0.2271962 0.16429,0.407936 0,0.3793908 -0.209553,0.5689898 -0.628974,0.5689898 -0.200029,0 -0.355503,-0.049611 -0.46681,-0.1489365 -0.111314,-0.099325 -0.166947,-0.239313 -0.166947,-0.4200528 0,-0.1791116 0.05459,-0.3151236 0.164287,-0.407936 0.111301,-0.092812 0.26627,-0.1393444 0.464687,-0.1393448 z m -17.826045,0.029282 c 0.26133,0 0.44853,0.1058869 0.56145,0.3175639 0.114538,0.210049 0.171732,0.5511707 0.171732,1.0233739 0,0.4526641 -0.05979,0.7889138 -0.179175,1.0087327 -0.119374,0.219819 -0.307087,0.3296811 -0.563578,0.3296811 -0.258104,0 -0.446861,-0.1067821 -0.566236,-0.3200883 -0.117759,-0.2149342 -0.176515,-0.5542635 -0.176515,-1.0183255 0,-0.4770882 0.05771,-0.8200019 0.173858,-1.0284225 0.11776,-0.2084209 0.310681,-0.3125153 0.578464,-0.3125153 z m 8.92153,0 c 0.261329,0 0.448527,0.1058869 0.56145,0.3175639 0.114527,0.210049 0.171731,0.5511707 0.171731,1.0233739 0,0.4526641 -0.05981,0.7889138 -0.179177,1.0087327 -0.119373,0.219819 -0.307083,0.3296811 -0.563576,0.3296811 -0.258098,0 -0.446862,-0.1067821 -0.566234,-0.3200883 -0.117761,-0.2149342 -0.176516,-0.5542635 -0.176516,-1.0183255 0,-0.4770882 0.05771,-0.8200019 0.173856,-1.0284225 0.117761,-0.2084209 0.310677,-0.3125153 0.578466,-0.3125153 z m 17.843056,0 c 0.26133,0 0.448532,0.1058869 0.56145,0.3175639 0.114527,0.210049 0.171732,0.5511707 0.171732,1.0233739 0,0.4526641 -0.05979,0.7889138 -0.179174,1.0087327 -0.119373,0.219819 -0.307087,0.3296811 -0.563576,0.3296811 -0.258104,0 -0.446863,-0.1067821 -0.566236,-0.3200883 -0.117759,-0.214934 -0.177048,-0.5542633 -0.177048,-1.0183253 0,-0.4770884 0.05824,-0.820002 0.174388,-1.0284227 0.117762,-0.2084207 0.310683,-0.3125152 0.578464,-0.3125153 z M 18.460305,2.2332205 v 0.6078649 h 0.568893 V 2.2332205 Z m 8.921528,0 v 0.6078649 h 0.568894 V 2.2332205 Z m 17.843058,0 v 0.6078649 h 0.568893 V 2.2332205 Z m -8.645588,0.3907702 c 0.227452,0 0.404254,0.052691 0.53008,0.1585296 0.125824,0.104211 0.188745,0.2539408 0.188745,0.4493354 0,0.2312165 -0.05824,0.4031214 -0.174389,0.5154733 -0.116147,0.1123486 -0.29295,0.1686271 -0.530082,0.1686271 -0.23552,0 -0.414396,-0.057171 -0.536994,-0.1711513 -0.120985,-0.1156078 -0.1813,-0.2830327 -0.1813,-0.5028519 0,-0.1856235 0.06188,-0.3349638 0.186086,-0.4473157 0.125825,-0.1139805 0.298466,-0.1706465 0.517854,-0.1706465 z m 2.533438,0.8426299 -0.40886,1.6165977 h 0.297737 l 0.752321,-1.6165977 z m -20.202639,2.1199544 -0.271155,0.00404 0.03615,2.9327967 H 15.74875 L 16.305947,7.9948129 13.886288,8.6511457 16.305947,9.307478 15.750876,8.7808974 h 3.199097 z m 61.925937,0 -0.04199,3.1943203 h 3.201222 L 83.440733,9.3074758 85.85986,8.6511434 83.440733,7.9948107 83.997399,8.523411 h -2.92581 l 0.03613,-2.9327972 z m -53.488233,0.00201 0.04042,8.831209 h -11.63734 l 0.555071,-0.526581 -2.419659,0.656332 2.419659,0.656333 -0.555071,-0.526581 H 27.6615 L 27.6211,5.5885835 Z m 12.523104,0 0.04041,14.643285 H 15.750881 l 0.555071,-0.526581 -2.419659,0.656332 2.419659,0.656334 -0.555071,-0.526581 h 24.43159 L 40.142057,5.588588 Z m 14.231381,0 -0.04042,21.443903 h 29.879153 l -0.556661,0.5286 2.419128,-0.656332 -2.419128,-0.656334 0.554539,0.52658 H 54.335166 l 0.03828,-21.1864125 z m 9.311777,0 -0.04042,14.902789 h 20.621599 l -0.554537,0.526581 2.419127,-0.656334 -2.419127,-0.656332 0.554537,0.526581 H 63.646927 L 63.68521,5.5885805 Z m 8.710985,0 -0.03984,9.090712 h 11.91008 l -0.554537,0.526581 2.419127,-0.656333 -2.419127,-0.656333 0.554537,0.526581 H 72.358492 l 0.03776,-8.831208 z M 1.4642066,7.0077877 c -0.3505704,0 -0.6212685,0.066373 -0.81186986,0.1989192 -0.19060142,0.1325459 -0.28604189,0.3204256 -0.28604189,0.5639411 0,0.2003604 0.0647252,0.3584814 0.19406186,0.4740741 C 0.68969335,8.358773 0.89991743,8.4436925 1.190925,8.4991769 l 0.1632245,0.03433 c 0.2910076,0.057027 0.4795501,0.1165706 0.5646403,0.1782194 0.086791,0.06165 0.1297293,0.14997 0.1297291,0.2655622 0,0.1248403 -0.059517,0.2219575 -0.1786433,0.2913107 -0.1191259,0.067815 -0.2891753,0.1019835 -0.5104093,0.1019835 -0.1650744,0 -0.3318295,-0.020007 -0.50030745,-0.060079 -0.16847802,-0.041612 -0.3394843,-0.103601 -0.5130677,-0.1852862 v 0.4397426 c 0.1837942,0.053945 0.35809515,0.09396 0.52316955,0.120159 0.1667762,0.027738 0.3269419,0.0414 0.4801038,0.0414 0.3675883,0 0.6557162,-0.070278 0.8650373,-0.2105313 C 2.425425,9.375735 2.531281,9.1854112 2.531281,8.9449783 2.531281,8.7338293 2.4603914,8.5698634 2.3191422,8.452729 2.1795945,8.334056 1.9434381,8.2423062 1.6098858,8.177574 L 1.448788,8.1452622 C 1.1969218,8.0944014 1.0292102,8.0412075 0.9458221,7.9857231 0.86243399,7.9286973 0.82087814,7.8511115 0.82087814,7.7524725 c 0,-0.1294635 0.0581358,-0.2265789 0.17385815,-0.2913107 0.11742401,-0.064731 0.29268161,-0.09744 0.52582791,-0.09744 0.1531619,0 0.3009987,0.015623 0.4439498,0.046448 0.142951,0.030825 0.2809036,0.07719 0.4136441,0.1388399 V 7.146627 C 2.2488212,7.1003892 2.1075739,7.0657419 1.9544121,7.0426234 1.8012502,7.0195053 1.6377898,7.0077877 1.4642066,7.0077877 Z m 3.0119464,0 c -0.428853,0 -0.7699091,0.1249335 -1.023477,0.3746145 -0.2518659,0.2481362 -0.3774901,0.583883 -0.3774901,1.0077226 0,0.4099686 0.1322134,0.7354814 0.3976937,0.9759161 0.2671823,0.240433 0.6290696,0.3604783 1.0851515,0.3604783 0.1820925,0 0.3616012,-0.017085 0.5385882,-0.050992 C 5.273606,9.641621 5.4465257,9.5923326 5.6150037,9.5276 V 9.1252175 c -0.1667761,0.080144 -0.3354446,0.1406714 -0.5056242,0.1807437 -0.168478,0.040073 -0.3427789,0.06008 -0.5231696,0.06008 -0.311429,0 -0.5547064,-0.076629 -0.7299916,-0.2292116 C 3.6826348,8.9827058 3.585281,8.7591954 3.5648599,8.4663605 h 2.159669 v -0.208007 c 0,-0.3853089 -0.1124446,-0.6893281 -0.3370828,-0.9128073 C 5.1645109,7.1205259 4.8607594,7.0077877 4.476153,7.0077877 Z m 3.2522641,0 c -0.445871,0 -0.7973428,0.1210289 -1.0543142,0.3630024 C 6.4188333,7.612764 6.291296,7.9451073 6.291296,8.3674055 c 0,0.4161339 0.1265809,0.7465106 0.3801488,0.9915672 0.2535678,0.2450565 0.5961119,0.3675465 1.0266667,0.3675465 0.1582705,0 0.3070578,-0.013665 0.4466082,-0.0414 C 8.2859688,9.6573783 8.4220055,9.6153957 8.5530473,9.559911 V 9.1671212 C 8.4203038,9.2333942 8.286605,9.2836652 8.1521633,9.317573 8.0194228,9.3499383 7.8852996,9.366041 7.7491522,9.366041 7.4445309,9.366041 7.2078427,9.2786786 7.0393649,9.1045179 6.8708865,8.9288169 6.7862866,8.6833589 6.7862866,8.3674055 c 0,-0.315953 0.0846,-0.5614377 0.2530783,-0.7355973 0.1684778,-0.1757005 0.405166,-0.2635427 0.7097873,-0.2635427 0.1361474,0 0.2702706,0.017085 0.4030111,0.050993 0.1344417,0.032366 0.2681405,0.081654 0.400884,0.1479268 V 7.1698512 C 8.4237077,7.1159083 8.2900085,7.0753881 8.1521633,7.0491868 8.0143177,7.0214452 7.8730697,7.0077877 7.7284171,7.0077877 Z m 84.1574529,0 c -0.40487,0 -0.726666,0.1322864 -0.966055,0.3968286 -0.237782,0.262909 -0.356758,0.6187343 -0.356758,1.0678024 0,0.4343718 0.125264,0.7792322 0.375899,1.0339763 0.252241,0.2547445 0.59396,0.3821877 1.02454,0.3821877 0.171908,0 0.341191,-0.018096 0.508284,-0.054021 0.167087,-0.035925 0.330083,-0.088429 0.489142,-0.1570148 V 9.251435 c -0.157452,0.084915 -0.316255,0.14889 -0.476916,0.1913465 -0.159059,0.042458 -0.324156,0.063614 -0.494456,0.063614 -0.294019,0 -0.523572,-0.081179 -0.689057,-0.2428431 C 91.13662,9.100255 91.044899,8.8634641 91.025619,8.5531987 h 2.038979 V 8.3330745 c 0,-0.4082436 -0.105874,-0.7310568 -0.317945,-0.9678383 C 92.536183,7.126822 92.248967,7.0077877 91.88587,7.0077877 Z m 2.853507,0 c -0.144594,0 -0.292912,0.016314 -0.445544,0.048973 -0.152633,0.031026 -0.310387,0.078183 -0.47266,0.1418685 v 0.4165187 c 0.134955,-0.075117 0.275413,-0.1315739 0.421619,-0.1691318 0.1462,-0.037559 0.296623,-0.056042 0.450864,-0.056042 0.242602,0 0.430754,0.056845 0.564107,0.1711518 0.134954,0.1126755 0.202571,0.2727444 0.202571,0.4801326 v 0.044429 h -0.622067 c -0.403263,0 -0.706719,0.078504 -0.910756,0.2352698 -0.202438,0.1567656 -0.30359,0.3890998 -0.30359,0.6977322 0,0.2645417 0.08071,0.4762245 0.242973,0.6346232 0.163879,0.1567653 0.384001,0.2352699 0.660342,0.2352699 0.218504,0 0.403518,-0.039252 0.554537,-0.1176344 0.151027,-0.080016 0.277339,-0.2035072 0.378561,-0.3700707 v 0.4165187 h 0.443417 V 8.252295 c 0,-0.4180416 -0.09644,-0.7302766 -0.289236,-0.9360312 -0.192797,-0.205755 -0.484723,-0.3084761 -0.875138,-0.3084761 z m 3.414958,0 c -0.213683,0 -0.39502,0.041035 -0.54444,0.1226835 -0.149413,0.080016 -0.271011,0.2030025 -0.364193,0.3695657 V 7.0739256 h -0.445551 v 2.7434701 h 0.445551 V 8.3719493 c 0,-0.3102626 0.06708,-0.5474426 0.200442,-0.712373 0.134955,-0.1665636 0.327294,-0.2499114 0.577929,-0.2499114 0.07071,0 0.135164,0.00702 0.193001,0.021708 0.05945,0.013065 0.113958,0.034725 0.163752,0.064119 l -0.0023,-0.4629673 c -0.045,-0.00816 -0.08587,-0.01389 -0.122816,-0.017166 -0.03694,-0.0049 -0.07103,-0.00758 -0.101558,-0.00758 z m -10.637247,0.066138 1.091532,2.6995466 -0.07976,0.2054822 c -0.08192,0.2188185 -0.15635,0.3577325 -0.223828,0.4165185 -0.06748,0.05878 -0.162341,0.08835 -0.28445,0.08835 h -0.260518 v 0.37714 h 0.35463 c 0.199218,0 0.358,-0.04983 0.476911,-0.149443 0.118889,-0.09961 0.241007,-0.313076 0.366328,-0.639671 L 90.143569,7.0739237 H 89.673567 L 88.830328,9.2196281 87.986561,7.0739256 Z M 4.4814697,7.3682655 c 0.2314446,0 0.4171176,0.069295 0.5566652,0.208007 0.1412491,0.1387081 0.2135204,0.3246508 0.2169239,0.5573779 l -1.6747805,0.00252 C 3.604103,7.8926553 3.6943361,7.7037924 3.8509016,7.569705 4.0091688,7.4356174 4.2193929,7.3682614 4.4814697,7.3682614 Z m 87.4097183,0.021708 c 0.218504,0 0.393553,0.07366 0.525295,0.2206287 0.133382,0.1469685 0.201515,0.3436152 0.204699,0.5901945 l -1.581208,0.00252 c 0.0225,-0.2580102 0.107927,-0.4582234 0.255734,-0.6002923 0.149419,-0.1420694 0.348058,-0.2130557 0.59548,-0.2130557 z m 3.127853,1.0481129 h 0.441293 v 0.1004701 c 0,0.2939352 -0.07496,0.5298348 -0.224372,0.7078292 -0.147809,0.1763617 -0.344875,0.2645527 -0.59069,0.2645524 -0.178338,6e-7 -0.319313,-0.046265 -0.423748,-0.139344 -0.102823,-0.094713 -0.154187,-0.2221561 -0.154187,-0.3821874 0,-0.200856 0.06862,-0.3428298 0.206827,-0.4261113 0.138162,-0.083282 0.386594,-0.125208 0.744877,-0.125209 z M 5.6479675,11.980768 v 0.538699 h 0.4700018 v -0.538699 z m 83.9633915,0.295856 v 1.484321 c -0.09319,-0.163298 -0.211636,-0.284116 -0.354629,-0.362497 -0.141381,-0.08002 -0.311716,-0.120159 -0.51094,-0.120159 -0.326146,0 -0.591867,0.132285 -0.797518,0.396829 -0.204037,0.264538 -0.306245,0.612463 -0.306245,1.043567 0,0.431106 0.102208,0.779027 0.306245,1.043569 0.205651,0.264542 0.471372,0.39683 0.797518,0.39683 0.199224,0 0.369559,-0.03926 0.51094,-0.11763 0.142993,-0.08001 0.261446,-0.201723 0.354629,-0.365022 v 0.411471 h 0.44342 v -3.811279 z m 12.837321,0 c -0.30365,0 -0.52534,0.07009 -0.66513,0.210531 -0.13977,0.138801 -0.20948,0.361063 -0.20948,0.66643 v 0.19084 h -0.42428 v 0.350382 h 0.42428 v 2.39309 h 0.44608 v -2.39309 h 0.72999 v -0.350382 h -0.72999 v -0.242337 c 0,-0.169826 0.0303,-0.287582 0.0914,-0.352906 0.0627,-0.06532 0.17325,-0.09794 0.3323,-0.09794 h 0.42428 v -0.374614 z m 12.4524,0 v 3.811273 h 0.44608 v -1.33993 l 1.37119,1.33993 h 0.57846 l -1.49189,-1.459583 1.43127,-1.283889 h -0.56622 l -1.32281,1.18342 V 12.276624 Z M 1.8906111,12.926393 c -0.1897572,0.0044 -0.3551242,0.04229 -0.4955225,0.11309 -0.1497583,0.07552 -0.278252,0.192644 -0.3854653,0.351392 V 12.988491 H 0.53749465 v 2.589485 H 1.0096233 v -1.463621 c 0,-0.251222 0.07089,-0.449836 0.2121388,-0.596253 0.1412493,-0.147959 0.3315986,-0.222144 0.5715522,-0.222144 0.2025141,0 0.352264,0.06002 0.4492665,0.180239 0.097002,0.118676 0.1456793,0.303154 0.1456793,0.552834 v 1.548945 h 0.4721285 v -1.463621 c 0,-0.252763 0.07089,-0.452359 0.2121389,-0.598777 0.1412491,-0.146417 0.3335118,-0.21962 0.5768689,-0.21962 0.1991102,0 0.3469472,0.06002 0.4439495,0.180239 0.097002,0.120216 0.1456793,0.304695 0.1456793,0.552834 v 1.548945 h 0.4721287 v -1.56308 c 0,-0.348321 -0.080773,-0.61623 -0.2424445,-0.80426 -0.1616707,-0.189571 -0.3912379,-0.284243 -0.6890525,-0.284243 -0.2212337,0 -0.4134963,0.04538 -0.5768686,0.136316 -0.1633738,0.09093 -0.3041954,0.231968 -0.4216194,0.42308 C 2.7113953,13.303925 2.6037326,13.164826 2.457378,13.069272 2.3127252,12.973707 2.1365109,12.926393 1.9288917,12.926393 c -0.012871,0 -0.025631,-2.85e-4 -0.038281,0 z m 6.5513156,0 c -0.1839736,0.0045 -0.3476798,0.04287 -0.4912687,0.115112 -0.1514601,0.07706 -0.2832488,0.193704 -0.3955675,0.34937 V 12.988491 H 7.0824304 v 2.589485 h 0.4726601 v -1.463621 c 0,-0.252763 0.073227,-0.452359 0.2195822,-0.598777 0.1463578,-0.146417 0.3461603,-0.21962 0.5997311,-0.21962 0.2110231,0 0.3692756,0.06102 0.4747868,0.182763 0.1055124,0.121759 0.1584397,0.305253 0.1584397,0.55031 v 1.548945 H 9.477101 v -1.56308 c 0,-0.357567 -0.084069,-0.627923 -0.2525466,-0.811328 -0.1684778,-0.18495 -0.4169632,-0.277175 -0.7454102,-0.277175 -0.012447,0 -0.024952,-3e-4 -0.037219,0 z m -2.7939592,0.0621 v 2.589484 h 0.4700018 v -2.589485 z m 86.2671455,0.289796 c -0.1446,0 -0.293445,0.01631 -0.446077,0.04897 -0.152633,0.03103 -0.309855,0.07869 -0.472127,0.142375 v 0.416014 c 0.134954,-0.07513 0.275413,-0.131067 0.42162,-0.168628 0.1462,-0.03756 0.296623,-0.05654 0.450856,-0.05654 0.242609,0 0.430233,0.05735 0.563581,0.171656 0.134955,0.112675 0.202565,0.272743 0.202565,0.480131 v 0.04392 h -0.621528 c -0.403268,0 -0.707246,0.0785 -0.91129,0.23527 -0.202437,0.156765 -0.30359,0.389099 -0.30359,0.697731 0,0.264541 0.08124,0.476225 0.243507,0.634622 0.16388,0.156768 0.384001,0.235272 0.660342,0.235272 0.218503,0 0.403518,-0.03926 0.554538,-0.11763 0.151027,-0.08001 0.276805,-0.203507 0.378021,-0.37007 v 0.416519 h 0.443422 v -1.565108 c 0,-0.418041 -0.09644,-0.729772 -0.289235,-0.935525 -0.192792,-0.205755 -0.484196,-0.308982 -0.874605,-0.308982 z m 7.613074,0 c -0.387196,0 -0.691185,0.127443 -0.911295,0.382188 -0.218503,0.254744 -0.327533,0.607509 -0.327509,1.058209 -2.9e-5,0.449068 0.109006,0.801834 0.327509,1.058211 0.22011,0.254745 0.524099,0.382188 0.911295,0.382188 0.385596,0 0.688523,-0.12744 0.908633,-0.382188 0.22012,-0.256377 0.33018,-0.609143 0.33018,-1.058211 0,-0.4507 -0.11006,-0.803465 -0.33018,-1.058209 -0.22011,-0.254745 -0.523037,-0.382188 -0.908633,-0.382188 z m 10.446913,0 c -0.40487,0 -0.72667,0.132286 -0.96607,0.396829 -0.23777,0.262907 -0.35675,0.61924 -0.35675,1.068307 0,0.434372 0.12527,0.778728 0.3759,1.033472 0.25224,0.254745 0.59343,0.382188 1.024,0.382188 0.17193,0 0.34174,-0.01809 0.50883,-0.05401 0.16708,-0.03592 0.33008,-0.08793 0.48913,-0.156512 v -0.426616 c -0.15744,0.08492 -0.31678,0.148891 -0.47744,0.191347 -0.15906,0.04246 -0.32363,0.06362 -0.49393,0.06362 -0.29401,0 -0.52357,-0.08066 -0.68905,-0.242338 -0.16386,-0.163298 -0.25559,-0.400089 -0.27489,-0.710354 h 2.03899 v -0.220637 c 0,-0.408243 -0.1064,-0.730551 -0.31847,-0.967332 -0.21048,-0.238415 -0.49715,-0.357954 -0.86025,-0.357954 z m 3.03693,0 c -0.40488,0 -0.7272,0.132286 -0.96659,0.396829 -0.23779,0.262907 -0.35675,0.61924 -0.35675,1.068307 0,0.434372 0.12525,0.778728 0.37589,1.033472 0.25225,0.254745 0.59396,0.382188 1.02454,0.382188 0.17191,0 0.3412,-0.01809 0.50828,-0.05401 0.16709,-0.03592 0.33008,-0.08793 0.48915,-0.156512 v -0.426616 c -0.15746,0.08492 -0.31625,0.148891 -0.47692,0.191347 -0.15906,0.04246 -0.32414,0.06362 -0.49445,0.06362 -0.29401,0 -0.52358,-0.08066 -0.68906,-0.242338 -0.16387,-0.163298 -0.25557,-0.400089 -0.27487,-0.710354 h 2.03897 v -0.220637 c 0,-0.408243 -0.10585,-0.730551 -0.31794,-0.967332 -0.21047,-0.238415 -0.49715,-0.357954 -0.86025,-0.357954 z m -19.337603,0.06614 1.091537,2.699547 -0.07923,0.205484 c -0.08193,0.218818 -0.156889,0.357732 -0.224367,0.416518 -0.06749,0.05879 -0.162342,0.08835 -0.284449,0.08835 h -0.259993 v 0.377138 h 0.354101 c 0.199219,0 0.358023,-0.04983 0.476911,-0.149445 0.118894,-0.09962 0.241007,-0.312572 0.366328,-0.639167 l 1.185636,-2.998431 h -0.469469 l -0.843773,2.145704 -0.843239,-2.145704 z m 10.875963,0 0.70607,2.743472 h 0.52317 l 0.58325,-2.248698 0.5806,2.248698 h 0.52317 l 0.70606,-2.743472 h -0.44342 l -0.55188,2.14116 -0.55453,-2.14116 h -0.52264 l -0.55189,2.14116 -0.55453,-2.14116 z M 88.854249,13.65543 c 0.23457,0 0.419584,0.09481 0.554539,0.284241 0.13496,0.187792 0.202571,0.447524 0.202571,0.779017 0,0.331495 -0.06761,0.592116 -0.202571,0.781542 -0.134955,0.187792 -0.319969,0.281718 -0.554539,0.281718 -0.234568,0 -0.419049,-0.09393 -0.554003,-0.281718 -0.133348,-0.189428 -0.19991,-0.450049 -0.19991,-0.781544 0,-0.331493 0.06656,-0.591225 0.19991,-0.779017 0.134954,-0.189424 0.319435,-0.284242 0.554003,-0.284242 z m 10.673938,0.0051 c 0.236182,0 0.423279,0.09571 0.561453,0.286767 0.13817,0.189426 0.20732,0.446481 0.20735,0.771444 0,0.326595 -0.0691,0.584543 -0.20735,0.773966 -0.138174,0.189423 -0.325271,0.284243 -0.561453,0.284243 -0.239389,0 -0.428069,-0.09393 -0.566236,-0.281718 -0.13656,-0.189425 -0.205227,-0.448262 -0.205227,-0.776491 0,-0.328228 0.06918,-0.586177 0.207356,-0.773969 0.138167,-0.189425 0.326325,-0.284242 0.564107,-0.284242 z m 10.451693,0 c 0.2185,0 0.39408,0.07366 0.52583,0.220629 0.13324,0.146967 0.20137,0.343615 0.20469,0.590194 l -1.5812,0.0025 c 0.0225,-0.258009 0.10793,-0.458222 0.25574,-0.600291 0.14943,-0.142069 0.34753,-0.213055 0.59494,-0.213055 z m 3.03693,0 c 0.21851,0 0.39356,0.07366 0.5253,0.220629 0.13328,0.146967 0.20137,0.343615 0.2047,0.590194 l -1.58068,0.0025 c 0.0225,-0.258009 0.1074,-0.458222 0.25521,-0.600291 0.14941,-0.142069 0.34805,-0.213055 0.59547,-0.213055 z m -20.822039,1.048618 h 0.44076 v 0.100467 c 0,0.293935 -0.07441,0.529835 -0.223834,0.70783 -0.147812,0.17636 -0.344873,0.264551 -0.59069,0.264551 -0.178338,0 -0.319846,-0.04676 -0.424281,-0.139844 -0.102822,-0.09471 -0.154181,-0.222157 -0.154181,-0.382187 0,-0.200858 0.06915,-0.34283 0.20735,-0.426112 0.138168,-0.08328 0.386599,-0.124702 0.744876,-0.124702 z M 0.53749465,17.898916 v 3.597209 H 1.0096233 v -1.463164 c 0,-0.252764 0.073228,-0.452361 0.2195824,-0.598778 0.1463546,-0.146415 0.3466943,-0.219619 0.6002624,-0.219619 0.2110231,0 0.3692755,0.0605 0.4747871,0.182259 0.1055113,0.121755 0.1579079,0.305253 0.1579079,0.550309 v 1.548945 H 2.9321649 V 19.9335 c 0,-0.357565 -0.084599,-0.628426 -0.2530778,-0.811833 -0.1684781,-0.184948 -0.416963,-0.277174 -0.7454104,-0.277174 -0.1991104,0 -0.3747928,0.03855 -0.5279546,0.11562 -0.15146,0.07707 -0.2837802,0.193201 -0.3960988,0.348867 V 17.898869 Z M 100.70903,18.547124 v 3.811273 h 0.44555 v -1.55046 c 0,-0.267807 0.0691,-0.478984 0.20736,-0.634119 0.13817,-0.155128 0.32685,-0.232744 0.56623,-0.232744 0.19923,0 0.34913,0.06437 0.44873,0.193366 0.0996,0.128999 0.14941,0.323483 0.14941,0.583126 v 1.640831 h 0.44341 v -1.655473 c 0,-0.378851 -0.0796,-0.665472 -0.23871,-0.859796 -0.15905,-0.195957 -0.39387,-0.293835 -0.70395,-0.293835 -0.18797,0 -0.35412,0.04054 -0.4987,0.122175 -0.143,0.08165 -0.26773,0.20514 -0.37378,0.37007 v -1.494419 z m -1.925719,0.289291 v 0.779016 h -0.325386 v 0.349877 h 0.325386 v 1.489369 c 0,0.342926 0.06499,0.579715 0.195117,0.710353 0.13017,0.129001 0.36652,0.193367 0.708731,0.193367 h 0.455641 v -0.377139 h -0.455641 c -0.184764,0 -0.307933,-0.03174 -0.368984,-0.09541 -0.05944,-0.06369 -0.08879,-0.207442 -0.08879,-0.43116 v -1.489366 h 0.913425 V 19.61544 h -0.913422 v -0.779016 z m -93.8068505,0.0081 c -0.4101334,0 -0.7313147,0.120045 -0.9644609,0.360479 -0.2314446,0.240432 -0.3471848,0.57376 -0.3471848,0.999139 0,0.42384 0.1157402,0.756662 0.3471848,0.998636 0.2331462,0.240433 0.5543275,0.360478 0.9644609,0.360478 0.4084316,0 0.7291879,-0.120045 0.962334,-0.360478 0.2331461,-0.241974 0.3498433,-0.574796 0.3498433,-0.998636 0,-0.425379 -0.1166972,-0.758707 -0.3498433,-0.999139 C 5.7056484,18.964535 5.3848921,18.84449 4.9764605,18.84449 Z m 6.8208755,0 c -0.226339,0 -0.418601,0.03855 -0.576868,0.11562 -0.158269,0.07552 -0.286762,0.191661 -0.385466,0.348867 v -0.401878 h -0.472129 v 2.58898 h 0.472129 V 20.13245 c 0,-0.292836 0.07089,-0.517329 0.212138,-0.672993 0.142952,-0.157206 0.347012,-0.235776 0.612493,-0.235776 0.07488,0 0.142898,0.0069 0.204164,0.0207 0.06296,0.0123 0.121105,0.03234 0.173857,0.06008 l -0.0027,-0.436713 c -0.04765,-0.0078 -0.09111,-0.01305 -0.130261,-0.01616 -0.03913,-0.0046 -0.07506,-0.007 -0.107404,-0.007 z m -4.7787067,0.0626 v 1.567121 c 0,0.356025 0.085556,0.626884 0.2557365,0.811833 0.1701796,0.184949 0.4190896,0.277174 0.7475365,0.277174 0.1991105,0 0.3739434,-0.03757 0.5237012,-0.113085 0.15146,-0.07706 0.2842052,-0.194187 0.3982257,-0.35139 V 21.49611 H 9.4132997 V 18.907131 H 8.9438292 v 1.467662 c 0,0.252762 -0.074184,0.452361 -0.222241,0.598778 -0.1463543,0.146415 -0.3461632,0.219617 -0.5997304,0.219617 -0.2110231,0 -0.3698074,-0.0605 -0.4753188,-0.182257 -0.1055113,-0.1233 -0.1579079,-0.307778 -0.1579079,-0.552834 V 18.907131 Z M 4.9764605,19.20499 c 0.2501643,0 0.4485909,0.09028 0.5949456,0.27061 0.1463577,0.178784 0.2195824,0.421824 0.2195824,0.728529 0,0.30825 -0.073225,0.551766 -0.2195824,0.73055 -0.1463547,0.178783 -0.3447813,0.268086 -0.5949456,0.268086 -0.253568,0 -0.4533763,-0.08883 -0.5997309,-0.266067 -0.1446529,-0.178784 -0.216924,-0.42278 -0.216924,-0.732569 0,-0.309787 0.073227,-0.553306 0.2195822,-0.730548 0.1463546,-0.178783 0.3452066,-0.268591 0.5970727,-0.268591 z m 84.1191735,0.344293 c -0.17915,0.0046 -0.335333,0.04464 -0.467874,0.119655 -0.141387,0.08001 -0.26245,0.204399 -0.363672,0.372594 v -0.426111 h -0.446073 v 2.742966 h 0.446073 v -1.55046 c 0,-0.266175 0.06656,-0.476461 0.199915,-0.631594 0.133376,-0.156765 0.313113,-0.235269 0.539649,-0.235269 0.191191,0 0.3327,0.06347 0.424276,0.19084 0.09159,0.125745 0.137176,0.32111 0.137176,0.585651 v 1.640832 h 0.446078 v -1.55046 c 0,-0.267807 0.06655,-0.478984 0.199908,-0.634119 0.133348,-0.155128 0.315218,-0.232744 0.544968,-0.232744 0.187978,0 0.327387,0.06347 0.418964,0.19084 0.09158,0.127381 0.137704,0.322742 0.137704,0.585651 v 1.640832 h 0.445544 v -1.655473 c 0,-0.369053 -0.07599,-0.653504 -0.228625,-0.852728 -0.152628,-0.200856 -0.369611,-0.300903 -0.650772,-0.300903 -0.208857,0 -0.390728,0.04804 -0.544961,0.14439 -0.15424,0.09633 -0.28684,0.245837 -0.397701,0.448326 -0.06588,-0.192691 -0.167545,-0.340014 -0.305713,-0.441258 -0.13656,-0.101247 -0.302701,-0.151461 -0.498712,-0.151461 -0.01213,0 -0.02418,-3e-4 -0.03613,0 z m 4.556997,0 c -0.37004,0.0076 -0.661375,0.134895 -0.874605,0.381683 -0.218505,0.254745 -0.328049,0.607509 -0.328049,1.058211 0,0.449068 0.109539,0.801832 0.328049,1.05821 0.220109,0.254745 0.52356,0.382188 0.910756,0.382188 0.385596,0 0.6885,-0.127441 0.908639,-0.382188 0.220105,-0.256378 0.330171,-0.609142 0.330171,-1.05821 0,-0.450702 -0.110072,-0.803466 -0.330171,-1.058211 -0.220139,-0.254744 -0.523043,-0.381683 -0.908639,-0.381683 -0.01207,0 -0.02424,-2.49e-4 -0.03614,0 z m 3.276187,0 c -0.17368,0.0048 -0.328059,0.04563 -0.463622,0.122175 -0.142987,0.08165 -0.267728,0.20514 -0.373764,0.37007 v -0.426111 h -0.445544 v 2.742966 h 0.445544 v -1.55046 c 0,-0.267807 0.06916,-0.478985 0.207356,-0.634119 0.138162,-0.155129 0.326841,-0.232745 0.56623,-0.232745 0.199225,0 0.348592,0.06436 0.448207,0.193365 0.09961,0.129 0.149403,0.323484 0.149403,0.583127 v 1.640832 h 0.443416 v -1.655474 c 0,-0.37885 -0.07914,-0.665472 -0.238196,-0.859795 -0.159052,-0.195957 -0.393854,-0.293835 -0.70394,-0.293835 -0.01178,0 -0.02348,-3e-4 -0.03509,0 z m -3.240036,0.381683 c 0.236176,0 0.423284,0.09571 0.561451,0.286767 0.138175,0.189424 0.207357,0.446481 0.207357,0.771444 0,0.326595 -0.06918,0.584541 -0.207357,0.773966 -0.138167,0.189425 -0.325275,0.284244 -0.561451,0.284244 -0.239389,0 -0.428063,-0.09393 -0.566231,-0.281719 -0.136566,-0.189424 -0.205227,-0.448263 -0.205227,-0.776491 0,-0.328229 0.06918,-0.586176 0.20735,-0.773969 0.138174,-0.189424 0.326325,-0.284242 0.564108,-0.284242 z m -4.077423,4.886648 v 1.484828 c -0.09319,-0.163298 -0.211636,-0.28462 -0.354629,-0.363004 -0.141381,-0.08001 -0.311716,-0.119654 -0.51094,-0.119654 -0.326146,0 -0.591867,0.132284 -0.797518,0.39683 -0.204037,0.26454 -0.306245,0.612461 -0.306245,1.043568 0,0.431079 0.102208,0.778521 0.306245,1.043063 0.205651,0.264544 0.471372,0.396831 0.797518,0.396831 0.199224,0 0.369559,-0.03926 0.51094,-0.11763 0.142993,-0.08001 0.261446,-0.201219 0.354629,-0.364517 V 28.6294 h 0.44342 v -3.81178 z m 12.837321,0 c -0.30365,0 -0.52534,0.07061 -0.66513,0.211038 -0.13977,0.138794 -0.20948,0.360558 -0.20948,0.665923 v 0.191346 h -0.42428 v 0.350381 h 0.42428 v 2.393092 h 0.44608 V 26.23631 h 0.72999 v -0.350381 h -0.72999 v -0.242841 c 0,-0.169834 0.0303,-0.287086 0.0914,-0.352402 0.0627,-0.06532 0.17325,-0.09796 0.3323,-0.09796 h 0.42428 v -0.37512 z m 15.23359,0 v 3.81178 h 0.44608 v -1.550461 c 0,-0.267809 0.0686,-0.479488 0.20682,-0.634624 0.13817,-0.155117 0.32738,-0.232745 0.56676,-0.232745 0.19923,0 0.34861,0.06436 0.4482,0.193365 0.0996,0.129 0.14942,0.323485 0.14942,0.583126 v 1.641339 h 0.44341 v -1.655979 c 0,-0.378848 -0.0796,-0.665473 -0.23873,-0.859797 -0.15905,-0.195956 -0.39385,-0.293834 -0.70393,-0.293834 -0.18799,0 -0.35413,0.04054 -0.49872,0.122175 -0.14301,0.08164 -0.26719,0.205139 -0.37323,0.370069 V 24.81761 Z m -1.92572,0.289292 v 0.779015 h -0.32486 v 0.350381 h 0.32486 v 1.488865 c 0,0.342926 0.0655,0.579717 0.19565,0.710356 0.13014,0.128999 0.36597,0.193871 0.7082,0.193871 h 0.45564 v -0.377645 h -0.45564 c -0.18476,0 -0.30739,-0.03174 -0.36846,-0.09542 -0.0595,-0.06369 -0.0892,-0.207442 -0.0892,-0.431161 v -1.488865 h 0.91341 v -0.350381 h -0.91341 v -0.779005 z m -23.841437,0.71288 c -0.1446,0 -0.293445,0.01632 -0.446077,0.04897 -0.152633,0.03104 -0.309855,0.07818 -0.472127,0.14187 v 0.41652 c 0.134954,-0.07512 0.275413,-0.131566 0.42162,-0.169133 0.1462,-0.03756 0.296623,-0.05604 0.450856,-0.05604 0.242609,0 0.430233,0.05684 0.563581,0.17115 0.134955,0.11268 0.202565,0.272746 0.202565,0.480136 v 0.04392 h -0.621528 c -0.403268,0 -0.707246,0.07851 -0.91129,0.235269 -0.202437,0.156767 -0.30359,0.389605 -0.30359,0.698241 0,0.264539 0.08124,0.476223 0.243507,0.634619 0.16388,0.156767 0.384001,0.234768 0.660342,0.234768 0.218503,0 0.403518,-0.03926 0.554538,-0.11763 0.151027,-0.08001 0.276805,-0.203 0.378021,-0.369566 v 0.41652 h 0.443422 v -1.565606 c 0,-0.418043 -0.09644,-0.729773 -0.289235,-0.935527 -0.192792,-0.205756 -0.484196,-0.308477 -0.874605,-0.308478 z m 7.613074,0 c -0.387196,0 -0.691185,0.127439 -0.911295,0.382187 -0.218503,0.254745 -0.327533,0.607506 -0.327509,1.058211 -2.9e-5,0.449043 0.109006,0.801328 0.327509,1.057704 0.22011,0.254747 0.524099,0.38219 0.911295,0.38219 0.385596,0 0.688523,-0.12744 0.908633,-0.38219 0.22012,-0.256376 0.33018,-0.608661 0.33018,-1.057704 0,-0.450705 -0.11006,-0.803466 -0.33018,-1.058211 -0.22011,-0.254742 -0.523037,-0.382187 -0.908633,-0.382187 z m 6.576833,0 c -0.1944,0 -0.36264,0.03965 -0.50402,0.119655 -0.14139,0.08001 -0.26244,0.204398 -0.36368,0.372593 v -0.426111 h -0.44607 v 2.743473 h 0.44607 v -1.550461 c 0,-0.266175 0.0665,-0.476965 0.19992,-0.632099 0.13335,-0.156763 0.31311,-0.23527 0.53965,-0.23527 0.19119,0 0.3327,0.06346 0.42428,0.19084 0.0916,0.125745 0.13769,0.321111 0.13769,0.585651 v 1.641339 h 0.44555 v -1.550461 c 0,-0.267809 0.0665,-0.479488 0.19991,-0.634624 0.13336,-0.155117 0.31522,-0.232745 0.54497,-0.232745 0.18798,0 0.32738,0.06346 0.41896,0.19084 0.0915,0.127365 0.13771,0.322743 0.13771,0.585651 v 1.641339 h 0.44554 v -1.655979 c 0,-0.369052 -0.0759,-0.653001 -0.22862,-0.852222 -0.15263,-0.200856 -0.3696,-0.301409 -0.65077,-0.301409 -0.20886,0 -0.3902,0.04805 -0.54443,0.144389 -0.15425,0.09635 -0.28685,0.245838 -0.3977,0.448328 -0.0659,-0.192693 -0.16808,-0.33951 -0.30625,-0.440754 -0.13656,-0.101247 -0.30269,-0.151966 -0.49871,-0.151966 z m 4.55699,0 c -0.38719,0 -0.69065,0.127439 -0.91076,0.382187 -0.21849,0.254745 -0.32804,0.607506 -0.32804,1.058211 0,0.449043 0.10955,0.801328 0.32804,1.057704 0.22011,0.254747 0.52357,0.38219 0.91076,0.38219 0.3856,0 0.68853,-0.12744 0.90864,-0.38219 0.22011,-0.256376 0.33018,-0.608661 0.33018,-1.057704 0,-0.450705 -0.11008,-0.803466 -0.33018,-1.058211 -0.22011,-0.254742 -0.52304,-0.382187 -0.90864,-0.382187 z m 3.27514,0 c -0.18798,0 -0.35412,0.04053 -0.49871,0.122175 -0.143,0.08164 -0.26774,0.205139 -0.37377,0.370069 v -0.426111 h -0.44555 v 2.743472 h 0.44555 V 27.07893 c 0,-0.267808 0.0692,-0.479487 0.20735,-0.634623 0.13817,-0.155118 0.32684,-0.232746 0.56623,-0.232746 0.19923,0 0.3486,0.06436 0.4482,0.193365 0.0996,0.129001 0.14942,0.323486 0.14942,0.583127 v 1.641338 h 0.4434 v -1.655978 c 0,-0.378848 -0.0791,-0.665474 -0.23818,-0.859797 -0.15906,-0.195956 -0.39386,-0.293834 -0.70394,-0.293834 z m -20.262723,0.06613 1.091537,2.699045 -0.07923,0.205986 c -0.08193,0.218821 -0.156889,0.357732 -0.224367,0.416519 -0.06749,0.05879 -0.162342,0.08786 -0.284449,0.08786 h -0.259993 v 0.37714 h 0.354101 c 0.199219,0 0.358023,-0.04983 0.476911,-0.149446 0.118894,-0.09962 0.241007,-0.312568 0.366328,-0.639168 l 1.185636,-2.997925 h -0.469469 l -0.843773,2.145704 -0.843239,-2.145704 z m -4.820178,0.311001 c 0.23457,0 0.419584,0.09483 0.554539,0.284243 0.13496,0.187792 0.202571,0.44752 0.202571,0.779017 0,0.331467 -0.06761,0.591612 -0.202571,0.781036 -0.134955,0.187794 -0.319969,0.281717 -0.554539,0.281717 -0.234568,0 -0.419049,-0.09393 -0.554003,-0.281717 -0.133348,-0.189419 -0.19991,-0.449564 -0.19991,-0.781031 0,-0.331496 0.06656,-0.591225 0.19991,-0.779017 0.134954,-0.189416 0.319435,-0.284243 0.554003,-0.284243 z m 10.651603,0.0051 c 0.0074,-1.84e-4 0.01491,0 0.02233,0 0.236182,0 0.423279,0.09519 0.561448,0.286263 0.13817,0.189425 0.20732,0.446984 0.20736,0.77195 0,0.326568 -0.0692,0.584539 -0.20736,0.773967 -0.138169,0.189424 -0.325266,0.283737 -0.561448,0.283737 -0.239389,0 -0.428063,-0.09342 -0.566236,-0.281214 -0.13656,-0.189425 -0.205227,-0.44829 -0.205227,-0.77649 0,-0.328232 0.06918,-0.586682 0.207356,-0.774474 0.133852,-0.183503 0.314446,-0.278005 0.541777,-0.283739 z m 11.133828,0 c 0.007,-1.84e-4 0.0149,0 0.0223,0 0.23617,0 0.42329,0.09519 0.56147,0.286263 0.13816,0.189425 0.20735,0.446984 0.20735,0.77195 0,0.326568 -0.0692,0.584539 -0.20735,0.773967 -0.13818,0.189424 -0.3253,0.283737 -0.56147,0.283737 -0.23939,0 -0.42806,-0.09342 -0.56623,-0.281214 -0.13656,-0.189425 -0.20469,-0.44829 -0.20469,-0.77649 0,-0.328232 0.0686,-0.586682 0.20682,-0.774474 0.13385,-0.183503 0.31444,-0.278005 0.54177,-0.283739 z M 92.194771,27.25013 h 0.44076 v 0.100467 c 0,0.293937 -0.07441,0.529836 -0.223834,0.707832 -0.147812,0.17636 -0.344873,0.264551 -0.59069,0.264551 -0.178338,0 -0.319846,-0.04626 -0.424281,-0.13935 -0.102822,-0.09471 -0.154181,-0.222152 -0.154181,-0.382189 0,-0.200828 0.06915,-0.342827 0.20735,-0.426109 0.138168,-0.08328 0.386599,-0.125205 0.744876,-0.125205 z"></path></svg>
    </div>
    </div>
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn selection(names: &[&str]) -> Option<Vec<String>> { Some(names.iter().map(|name| (*name).to_string()).collect()) }

    #[test]
    fn epg_update_dto_keeps_targets_and_epg_sources() {
        let dto = build_schedule_dto(
            "0 0 5 * * * *".to_string(),
            ScheduleTaskType::EpgUpdate,
            selection(&["main"]),
            selection(&["guide"]),
            None,
            None,
            false,
        );
        assert_eq!(dto.task_type, ScheduleTaskType::EpgUpdate);
        assert_eq!(dto.targets, selection(&["main"]));
        assert_eq!(dto.epg_sources, selection(&["guide"]));
        assert_eq!(dto.plugin, None);
        assert_eq!(dto.task, None);
        assert!(!dto.replace_target_contents);
    }

    #[test]
    fn a_name_replaces_all_and_all_replaces_the_names() {
        let multi = |names: &[&str]| {
            DropDownSelection::Multi(
                names
                    .iter()
                    .map(|name| if *name == "*" { ALL_OPTION_ID.to_string() } else { name_option_id(name) })
                    .collect(),
            )
        };
        let next = |previous: Option<Vec<String>>, picked| next_selection(previous.as_deref(), picked);

        assert_eq!(next(None, multi(&["*", "guide"])), selection(&["guide"]));
        assert_eq!(next(selection(&["guide"]), multi(&["guide", "news"])), selection(&["guide", "news"]));
        assert_eq!(next(selection(&["guide"]), multi(&["guide", "*"])), None);
        assert_eq!(next(selection(&["guide"]), multi(&[])), None);
        assert_eq!(next(selection(&["guide"]), DropDownSelection::Empty), None);
        assert_eq!(next(selection(&["guide"]), DropDownSelection::Single(ALL_OPTION_ID.to_string())), None);
        assert_eq!(next(None, DropDownSelection::Single(name_option_id("guide"))), selection(&["guide"]));
        // A configurable name keeps its own identity, also when it looks like a marker.
        let marker_named = "__all_epg_sources__";
        assert_eq!(
            next(selection(&[marker_named]), DropDownSelection::Single(name_option_id(marker_named))),
            selection(&[marker_named])
        );
        assert_eq!(next(selection(&[marker_named]), DropDownSelection::Single(ALL_OPTION_ID.to_string())), None);
    }

    #[test]
    fn a_source_named_like_the_all_sentinel_stays_a_named_selection() {
        let dto = build_schedule_dto(
            "0 0 5 * * * *".to_string(),
            ScheduleTaskType::EpgUpdate,
            selection(&["__all_targets__"]),
            selection(&["__all_epg_sources__"]),
            None,
            None,
            false,
        );
        assert_eq!(dto.epg_sources, selection(&["__all_epg_sources__"]));
        assert_eq!(dto.targets, selection(&["__all_targets__"]));
    }

    #[test]
    fn no_selection_saves_as_none() {
        let dto =
            build_schedule_dto("0 0 5 * * * *".to_string(), ScheduleTaskType::EpgUpdate, None, None, None, None, false);
        assert_eq!(dto.targets, None);
        assert_eq!(dto.epg_sources, None);

        let empty = build_schedule_dto(
            "0 0 5 * * * *".to_string(),
            ScheduleTaskType::EpgUpdate,
            selection(&[]),
            None,
            None,
            None,
            false,
        );
        assert_eq!(empty.targets, None);
        assert_eq!(empty.epg_sources, None);
    }

    #[test]
    fn other_types_drop_epg_sources_and_targets() {
        let playlist = build_schedule_dto(
            "0 0 8 * * * *".to_string(),
            ScheduleTaskType::PlaylistUpdate,
            selection(&["main"]),
            selection(&["guide"]),
            None,
            None,
            true,
        );
        assert_eq!(playlist.targets, selection(&["main"]));
        assert_eq!(playlist.epg_sources, None);
        assert_eq!(playlist.plugin, None);
        assert_eq!(playlist.task, None);
        assert!(playlist.replace_target_contents);

        for task_type in [
            ScheduleTaskType::LibraryScan,
            ScheduleTaskType::GeoIpUpdate,
            ScheduleTaskType::ImdbRatingsUpdate,
            ScheduleTaskType::EpgUpdate,
            ScheduleTaskType::PluginTask,
            ScheduleTaskType::AliasAccountCheck,
        ] {
            let other = build_schedule_dto(
                "0 0 20 * * * *".to_string(),
                task_type,
                selection(&["main"]),
                selection(&["guide"]),
                Some("sports".to_string()),
                Some("refresh".to_string()),
                true,
            );
            assert!(!other.replace_target_contents, "{task_type:?} must clear replace_target_contents");
            if task_type == ScheduleTaskType::LibraryScan {
                assert_eq!(other.targets, None);
                assert_eq!(other.epg_sources, None);
                assert_eq!(other.plugin, None);
                assert_eq!(other.task, None);
            }
        }
    }

    #[test]
    fn plugin_task_dto_keeps_plugin_and_task_only() {
        let dto = build_schedule_dto(
            "0 0 4 * * * *".to_string(),
            ScheduleTaskType::PluginTask,
            selection(&["main"]),
            selection(&["guide"]),
            Some("sports".to_string()),
            Some("refresh".to_string()),
            false,
        );
        assert_eq!(dto.plugin.as_deref(), Some("sports"));
        assert_eq!(dto.task.as_deref(), Some("refresh"));
        assert_eq!(dto.targets, None);
        assert_eq!(dto.epg_sources, None);
        assert!(!dto.replace_target_contents);
    }

    #[test]
    fn stale_names_keep_unknown_names() {
        let available = vec!["guide".to_string()];
        let selected = selection(&["guide", "gone"]);
        assert_eq!(stale_names(selected.as_deref(), &available), vec!["gone".to_string()]);
        assert_eq!(stale_names(None, &available), Vec::<String>::new());
        let known = selection(&["guide"]);
        assert_eq!(stale_names(known.as_deref(), &available), Vec::<String>::new());
        assert_eq!(stale_names(selection(&["missing"]).as_deref(), &available), vec!["missing".to_string()]);
        // A name that looks like a marker is a name: known when the configuration carries it.
        let marker_named = vec!["__all_epg_sources__".to_string()];
        assert_eq!(stale_names(selection(&["__all_epg_sources__"]).as_deref(), &marker_named), Vec::<String>::new());
    }
}
