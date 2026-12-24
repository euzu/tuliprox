use super::{common::CommonInputForm, ConfigInputFormAction, ConfigInputFormState, LABEL_DIRECTORIES};
use crate::{
    app::{
        components::{DropDownOption, DropDownSelection, Select},
        context::ConfigContext,
    },
    config_field_child, config_field_tags,
    i18n::{use_translation, YewI18n},
};
use shared::model::resolve_scan_directory_names_lenient;
use std::rc::Rc;
use yew::{component, html, use_context, Callback, Html, Properties, UseReducerHandle};

#[derive(Properties, Clone)]
pub(super) struct LibraryInputFormProps {
    pub state: UseReducerHandle<ConfigInputFormState>,
    pub allow_write: bool,
}

impl PartialEq for LibraryInputFormProps {
    fn eq(&self, _other: &Self) -> bool { false }
}

/// The configured scan directory names an input can select, with the
/// same derived names the backend assigns on prepare. Without
/// `ConfigRead` the config is masked, so the names ride in the
/// source-scoped `library_directories` field instead; the config
/// scan directories stay the fallback for older responses.
fn directory_option_names(config_ctx: &Option<ConfigContext>) -> Vec<String> {
    let names_only = config_ctx
        .as_ref()
        .and_then(|ctx| ctx.config.as_ref())
        .map(|config| config.library_directories.iter().map(|dir| dir.name.clone()).collect::<Vec<String>>())
        .unwrap_or_default();
    if !names_only.is_empty() {
        return names_only;
    }
    let scan_directories = config_ctx
        .as_ref()
        .and_then(|ctx| ctx.config.as_ref())
        .and_then(|config| config.config.library.as_ref())
        .map(|library| library.scan_directories.clone())
        .unwrap_or_default();
    resolve_scan_directory_names_lenient(&scan_directories)
}

fn selected_in_option_order(selected: &[String], options: &[String]) -> Vec<String> {
    options.iter().filter(|name| selected.contains(name)).cloned().collect()
}

#[component]
pub(super) fn LibraryInputForm(props: &LibraryInputFormProps) -> Html {
    let translate = use_translation();
    let config_ctx = use_context::<ConfigContext>();
    let extra = render_directories_field(props.state.clone(), props.allow_write, &translate, &config_ctx);
    html! { <CommonInputForm state={props.state.clone()} allow_write={props.allow_write} show_url={false} extra={extra} /> }
}

pub(super) fn render_directories_field(
    state: UseReducerHandle<ConfigInputFormState>,
    allow_write: bool,
    translate: &YewI18n,
    config_ctx: &Option<ConfigContext>,
) -> Html {
    let option_names = directory_option_names(config_ctx);
    let selected = state.form.directories.clone();

    if allow_write {
        let options = Rc::new(
            option_names
                .iter()
                .map(|name| DropDownOption::new(name, html! { { name.clone() } }, selected.contains(name)))
                .collect::<Vec<_>>(),
        );
        let state = state.clone();
        let ordered_names = option_names.clone();
        let on_select = Callback::from(move |(_name, selection): (String, DropDownSelection)| {
            let picked = match selection {
                DropDownSelection::Multi(values) => values,
                DropDownSelection::Single(value) => vec![value],
                DropDownSelection::Empty => Vec::new(),
            };
            state.dispatch(ConfigInputFormAction::Directories(selected_in_option_order(&picked, &ordered_names)));
        });
        html! {
            { config_field_child!(translate.t(LABEL_DIRECTORIES), "INPUT_FORM.DIRECTORIES", {
                let on_select = on_select.clone();
                html! { <Select name="input_directories" aria_label={Some(translate.t(LABEL_DIRECTORIES))} multi_select={true} {options} on_select={on_select} /> }
            }) }
        }
    } else {
        html! { { config_field_tags!(state.form, translate.t(LABEL_DIRECTORIES), directories, "INPUT_FORM.DIRECTORIES") } }
    }
}
