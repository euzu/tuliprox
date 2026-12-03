use crate::{
    app::components::{
        plugins::{
            plugin_i18n::translate_schema,
            plugin_slot::{use_plugin_ui, PluginBadge, PluginUiContext},
            schema_form::{prefill_defaults, schema_supported, SchemaForm},
        },
        AppIcon, Card, ContentDialog, LoadingIndicator, TextButton,
    },
    hooks::{use_key_down, use_service_context, use_unsaved_changes_guard},
    i18n::{use_translation, YewI18n},
    model::{DialogAction, DialogActions, DialogResult},
    services::PluginSaveError,
};
use serde_json::Value;
use shared::model::{
    permission::Permission, PluginFieldErrorDto, PluginSecretDto, PluginSettingsDto, PluginSettingsSaveDto,
};
use std::{cell::Cell, rc::Rc};
use yew::{
    component, hook, html, platform::spawn_local, use_effect_with, use_mut_ref, use_state, Callback, Html, Properties,
};

#[derive(Properties, Clone, PartialEq)]
pub struct PluginSettingsProps {
    pub plugin_id: String,
    /// Shown in the dialog title.
    pub plugin_name: String,
    pub on_close: Callback<()>,
    /// `PluginSummaryDto::settings_review`: why the stored settings need a
    /// look (the settings schema moved on and no migration ran or it failed).
    /// Shown as a notice above the form; saving the settings clears it.
    #[prop_or_default]
    pub settings_review: Option<String>,
}

#[derive(Properties, Clone, PartialEq)]
pub struct PluginSettingsPanelProps {
    pub plugin_id: String,
    pub plugin_name: String,
    pub page_title: String,
    pub on_back: Callback<()>,
    #[prop_or_default]
    pub on_saved: Option<Callback<()>>,
}

/// What the dialog or panel shows once the settings are loaded.
#[derive(Clone, PartialEq)]
struct LoadedSettings {
    schema: Option<Value>,
    secrets: Vec<PluginSecretDto>,
    /// The saved settings, as the server returned them (secrets masked).
    saved: Value,
}

struct PluginSettingsEditor {
    loaded: Option<LoadedSettings>,
    loading: bool,
    load_error: Option<String>,
    draft: Value,
    field_errors: Vec<PluginFieldErrorDto>,
    top_error: Option<String>,
    warnings: Vec<String>,
    saving: bool,
    generation: u32,
    can_save: bool,
    is_dirty: bool,
    on_change: Callback<Value>,
    save: Callback<()>,
    reset_draft: Callback<()>,
}

/// Computes the initial form object by prefilling schema defaults over saved settings.
fn baseline_settings(schema: Option<&Value>, settings: &Value) -> Value {
    schema.map_or_else(|| settings.clone(), |schema| prefill_defaults(schema, settings))
}

/// Returns `true` when `draft` differs from the prefilled saved baseline.
fn settings_dirty(saved_baseline: &Value, draft: &Value) -> bool { draft != saved_baseline }

/// Shared settings state loader, draft holder, and save/reset actions for both
/// [`PluginSettings`] (dialog) and [`PluginSettingsPanel`] (inline View/Edit panel).
#[hook]
fn use_plugin_settings_editor(plugin_id: String, on_saved: Option<Callback<()>>) -> PluginSettingsEditor {
    let translate = use_translation();
    let services = use_service_context();

    let loaded = use_state(|| None::<LoadedSettings>);
    let loading = use_state(|| true);
    let load_error = use_state(|| None::<String>);
    let saved_baseline = use_state(|| Value::Object(serde_json::Map::new()));
    let draft = use_state(|| Value::Object(serde_json::Map::new()));
    let field_errors = use_state(Vec::<PluginFieldErrorDto>::new);
    let top_error = use_state(|| None::<String>);
    let warnings = use_state(Vec::<String>::new);
    let saving = use_state(|| false);
    // Bumped after every load, save, and reset so the form is rebuilt from `draft`.
    let generation = use_state(|| 0_u32);
    // Incremented on plugin_id change so late responses from a previous plugin are ignored.
    let request_seq = use_mut_ref(|| 0_u64);
    let mounted = use_mut_ref(|| Rc::new(Cell::new(true)));

    {
        let mounted = mounted.clone();
        use_effect_with((), move |()| {
            let guard = Rc::clone(&mounted.borrow());
            move || guard.set(false)
        });
    }

    {
        let services = services.clone();
        let loaded = loaded.clone();
        let loading = loading.clone();
        let load_error = load_error.clone();
        let saved_baseline = saved_baseline.clone();
        let draft = draft.clone();
        let field_errors = field_errors.clone();
        let top_error = top_error.clone();
        let warnings = warnings.clone();
        let saving = saving.clone();
        let generation = generation.clone();
        let request_seq = request_seq.clone();
        use_effect_with(plugin_id.clone(), move |plugin_id| {
            let plugin_id = plugin_id.clone();
            let seq = {
                let mut guard = request_seq.borrow_mut();
                *guard = guard.wrapping_add(1);
                *guard
            };
            let request_seq = request_seq.clone();
            let cancelled = Rc::new(Cell::new(false));
            let cancelled_task = Rc::clone(&cancelled);
            loaded.set(None);
            load_error.set(None);
            field_errors.set(Vec::new());
            top_error.set(None);
            warnings.set(Vec::new());
            saving.set(false);
            loading.set(true);
            spawn_local(async move {
                match services.plugins.get_settings(&plugin_id).await {
                    Ok(dto) => {
                        if cancelled_task.get() || *request_seq.borrow() != seq {
                            return;
                        }
                        let initial = baseline_settings(dto.schema.as_ref(), &dto.settings);
                        draft.set(initial.clone());
                        saved_baseline.set(initial);
                        loaded.set(Some(LoadedSettings {
                            schema: dto.schema,
                            secrets: dto.secrets,
                            saved: dto.settings,
                        }));
                        load_error.set(None);
                        generation.set(*generation + 1);
                    }
                    Err(err) => {
                        if cancelled_task.get() || *request_seq.borrow() != seq {
                            return;
                        }
                        load_error.set(Some(err.to_string()));
                    }
                }
                loading.set(false);
            });
            move || cancelled.set(true)
        });
    }

    let on_change = {
        let draft = draft.clone();
        Callback::from(move |value: Value| draft.set(value))
    };

    let can_save = loaded.as_ref().and_then(|settings| settings.schema.as_ref()).is_some_and(schema_supported);
    let is_dirty = settings_dirty(&saved_baseline, &draft);

    let reset_draft = {
        let saved_baseline = saved_baseline.clone();
        let draft = draft.clone();
        let field_errors = field_errors.clone();
        let top_error = top_error.clone();
        let generation = generation.clone();
        Callback::from(move |()| {
            draft.set((*saved_baseline).clone());
            field_errors.set(Vec::new());
            top_error.set(None);
            generation.set(*generation + 1);
        })
    };

    let save = {
        let services = services.clone();
        let loaded = loaded.clone();
        let saved_baseline = saved_baseline.clone();
        let draft = draft.clone();
        let field_errors = field_errors.clone();
        let top_error = top_error.clone();
        let warnings = warnings.clone();
        let saving = saving.clone();
        let generation = generation.clone();
        let request_seq = request_seq.clone();
        let mounted = mounted.clone();
        Callback::from(move |()| {
            if *saving {
                return;
            }
            saving.set(true);
            let seq = *request_seq.borrow();
            let services = services.clone();
            let plugin_id = plugin_id.clone();
            let translate = translate.clone();
            let loaded = loaded.clone();
            let saved_baseline = saved_baseline.clone();
            let draft = draft.clone();
            let field_errors = field_errors.clone();
            let top_error = top_error.clone();
            let warnings = warnings.clone();
            let saving = saving.clone();
            let generation = generation.clone();
            let request_seq = request_seq.clone();
            let mounted_guard = Rc::clone(&mounted.borrow());
            let on_saved = on_saved.clone();
            let body = PluginSettingsSaveDto { settings: (*draft).clone() };
            spawn_local(async move {
                match services.plugins.save_settings(&plugin_id, &body).await {
                    Ok(PluginSettingsDto { settings, schema, secrets, warnings: notes }) => {
                        services.toastr.success(translate.t("MESSAGES.PLUGIN_SETTINGS_SAVED"));
                        if !mounted_guard.get() || *request_seq.borrow() != seq {
                            return;
                        }
                        let schema = schema.or_else(|| loaded.as_ref().and_then(|current| current.schema.clone()));
                        let next = baseline_settings(schema.as_ref(), &settings);
                        draft.set(next.clone());
                        saved_baseline.set(next);
                        loaded.set(Some(LoadedSettings { schema, secrets, saved: settings }));
                        field_errors.set(Vec::new());
                        top_error.set(None);
                        warnings.set(notes);
                        generation.set(*generation + 1);
                        if let Some(cb) = on_saved.as_ref() {
                            cb.emit(());
                        }
                    }
                    Err(PluginSaveError::Invalid(dto)) => {
                        if !mounted_guard.get() || *request_seq.borrow() != seq {
                            return;
                        }
                        top_error.set(Some(dto.error));
                        field_errors.set(dto.fields);
                        warnings.set(Vec::new());
                    }
                    Err(PluginSaveError::Other(message)) => {
                        services.toastr.error(message);
                        if !mounted_guard.get() || *request_seq.borrow() != seq {
                            return;
                        }
                    }
                }
                saving.set(false);
            });
        })
    };

    PluginSettingsEditor {
        loaded: (*loaded).clone(),
        loading: *loading,
        load_error: (*load_error).clone(),
        draft: (*draft).clone(),
        field_errors: (*field_errors).clone(),
        top_error: (*top_error).clone(),
        warnings: (*warnings).clone(),
        saving: *saving,
        generation: *generation,
        can_save,
        is_dirty,
        on_change,
        save,
        reset_draft,
    }
}

/// The "settings need review" notice: what to do, then the server's reason.
/// Nothing when the plugin has no review.
fn review_notice(hint: &str, review: Option<&str>) -> Html {
    match review {
        Some(reason) => html! {
            <div class="tp__plugin-settings__review" role="status">
                <AppIcon name="Warning"/>{ " " }{ hint }{ " " }{ reason }
            </div>
        },
        None => html! {},
    }
}

fn pretty_json(value: &Value) -> String { serde_json::to_string_pretty(value).unwrap_or_else(|_| value.to_string()) }

fn render_settings_body(
    translate: &YewI18n,
    plugin_id: &str,
    plugin_ui: Option<&PluginUiContext>,
    editor: &PluginSettingsEditor,
    settings_review: Option<&str>,
    readonly: bool,
) -> Html {
    // The plugin's own texts for the active language: the schema's titles and descriptions are
    // keys of its locale files.
    let strings = plugin_ui.map(|ui| ui.strings_for(plugin_id)).unwrap_or_default();
    if let Some(message) = editor.load_error.as_ref() {
        html! {
            <div class="tp__plugin-settings__error tp__input-error" role="alert">
                { format!("{} {message}", translate.t("MESSAGES.PLUGIN_SETTINGS_LOAD_FAILED")) }
            </div>
        }
    } else if let Some(settings) = editor.loaded.as_ref() {
        let form = if let Some(schema) = settings.schema.as_ref() {
            html! {
                <SchemaForm
                    key={editor.generation.to_string()}
                    schema={translate_schema(schema, &strings)}
                    value={editor.draft.clone()}
                    secrets={settings.secrets.clone()}
                    errors={editor.field_errors.clone()}
                    plugin_id={Some(plugin_id.to_owned())}
                    readonly={readonly}
                    on_change={editor.on_change.clone()}
                />
            }
        } else {
            // A plugin whose configuration lives on each input or output says so, instead of the
            // generic read-only note that reads like a broken package.
            let configures_form = plugin_ui
                .and_then(|ui| ui.plugin(plugin_id))
                .is_some_and(|plugin| !plugin.input_form.is_empty() || !plugin.output_form.is_empty());
            let key = if configures_form {
                "MESSAGES.PLUGIN_SETTINGS_NO_SCHEMA_USE_FORM"
            } else {
                "MESSAGES.PLUGIN_SETTINGS_NO_SCHEMA"
            };
            html! { <p class="tp__plugin-settings__note">{ translate.t(key) }</p> }
        };
        // Without a schema, or when the form cannot render it, the settings are shown as they are stored.
        let read_only = if editor.can_save {
            html! {}
        } else {
            html! { <pre class="tp__plugin-settings__json"><code>{ pretty_json(&settings.saved) }</code></pre> }
        };
        html! {
            <>
                { review_notice(&translate.t("MESSAGES.PLUGIN_SETTINGS_REVIEW"), settings_review) }
                {
                    if let Some(error) = editor.top_error.as_ref() {
                        html! { <div class="tp__plugin-settings__error tp__input-error" role="alert">{ error.clone() }</div> }
                    } else {
                        html! {}
                    }
                }
                { form }
                { read_only }
                if !editor.warnings.is_empty() {
                    <ul class="tp__plugin-settings__warnings">
                        { for editor.warnings.iter().map(|warning| html! {
                            <li><AppIcon name="Warning"/>{ " " }{ warning.clone() }</li>
                        }) }
                    </ul>
                }
            </>
        }
    } else {
        html! {}
    }
}

/// The settings dialog of one plugin: loads `GET …/settings`, edits them with a
/// [`SchemaForm`] over the shipped schema and saves with `PUT …/settings`.
#[component]
pub fn PluginSettings(props: &PluginSettingsProps) -> Html {
    let translate = use_translation();
    let services = use_service_context();
    let plugin_ui = use_plugin_ui();
    let can_write = services.auth.has_permission(Permission::SystemWrite);
    let editor = use_plugin_settings_editor(props.plugin_id.clone(), None);

    let on_result = {
        let on_close = props.on_close.clone();
        let save = editor.save.clone();
        let can_save = can_write && editor.can_save;
        Callback::from(move |result: DialogResult| match result {
            DialogResult::Ok if can_save => save.emit(()),
            DialogResult::Ok => {}
            DialogResult::Cancel => on_close.emit(()),
        })
    };

    let actions = DialogActions {
        left: Some(vec![DialogAction::new(
            "close",
            "LABEL.CLOSE",
            DialogResult::Cancel,
            Some("Close".to_owned()),
            Some("secondary".to_owned()),
        )]),
        right: vec![DialogAction::new(
            "save",
            "LABEL.SAVE",
            DialogResult::Ok,
            Some("Save".to_owned()),
            Some("primary".to_owned()),
        )
        .with_disabled(editor.saving || editor.loading || !editor.can_save || !can_write)],
    };

    let body = render_settings_body(
        &translate,
        &props.plugin_id,
        plugin_ui.as_ref(),
        &editor,
        props.settings_review.as_deref(),
        !can_write,
    );

    let content = html! {
        <div class="tp__plugin-settings">
            <h2>{ format!("{} - {}", translate.t("LABEL.SETTINGS"), props.plugin_name) }</h2>
            <LoadingIndicator loading={editor.loading || editor.saving} />
            <div class="tp__plugin-settings__body">{ body }</div>
        </div>
    };

    html! {
        <ContentDialog
            content={content}
            actions={actions}
            close_on_backdrop_click={false}
            close_on_confirm={false}
            on_confirm={on_result}
        />
    }
}

/// Inline View/Edit settings panel for a plugin menu page, matching `ConfigView`
/// (View mode by default, header Edit toggle, Save toolbar, Ctrl/Cmd+S, and unsaved-changes guard).
#[component]
pub fn PluginSettingsPanel(props: &PluginSettingsPanelProps) -> Html {
    let translate = use_translation();
    let services = use_service_context();
    let plugin_ui = use_plugin_ui();
    let can_write = services.auth.has_permission(Permission::SystemWrite);
    let edit_mode = use_state(|| false);

    {
        let edit_mode = edit_mode.clone();
        use_effect_with(props.plugin_id.clone(), move |_| {
            edit_mode.set(false);
            || ()
        });
    }

    let on_saved_cb = {
        let edit_mode = edit_mode.clone();
        let on_saved = props.on_saved.clone();
        Callback::from(move |()| {
            edit_mode.set(false);
            if let Some(cb) = on_saved.as_ref() {
                cb.emit(());
            }
        })
    };

    let editor = use_plugin_settings_editor(props.plugin_id.clone(), Some(on_saved_cb));
    let can_edit = can_write && editor.can_save;

    let handle_back = {
        let on_back = props.on_back.clone();
        Callback::from(move |_| on_back.emit(()))
    };

    let handle_toggle_edit = {
        let edit_mode = edit_mode.clone();
        let reset_draft = editor.reset_draft.clone();
        Callback::from(move |_| {
            if *edit_mode {
                reset_draft.emit(());
                edit_mode.set(false);
            } else if can_edit {
                edit_mode.set(true);
            }
        })
    };

    let handle_save = {
        let services = services.clone();
        let translate = translate.clone();
        let edit_mode = edit_mode.clone();
        let save = editor.save.clone();
        let is_dirty = editor.is_dirty;
        Callback::from(move |_| {
            if !can_edit {
                return;
            }
            if !is_dirty {
                edit_mode.set(false);
                services.toastr.info(translate.t("MESSAGES.SAVE.NO_CHANGES"));
                return;
            }
            save.emit(());
        })
    };

    use_unsaved_changes_guard(*edit_mode && editor.is_dirty);

    let latest_save = use_mut_ref(|| handle_save.clone());
    *latest_save.borrow_mut() = handle_save.clone();

    {
        let latest_save = latest_save.clone();
        let can_save_shortcut = *edit_mode && can_edit;
        use_key_down(can_save_shortcut, move |event: &web_sys::KeyboardEvent| {
            if can_save_shortcut
                && !event.repeat()
                && event.key().eq_ignore_ascii_case("s")
                && (event.ctrl_key() || event.meta_key())
            {
                event.prevent_default();
                let save_cb = latest_save.borrow().clone();
                save_cb.emit(String::new());
            }
        });
    }

    let body = render_settings_body(
        &translate,
        &props.plugin_id,
        plugin_ui.as_ref(),
        &editor,
        None,
        !(*edit_mode && can_write),
    );

    html! {
        <div class="tp__config-view tp__plugin-settings-panel">
            <div class="tp__config-view__header">
                <div class="tp__plugin-page__title">
                    <h1>{ format!("{} - {}", props.page_title, translate.t("LABEL.SETTINGS")) }</h1>
                    <PluginBadge name={props.plugin_name.clone()} />
                </div>
                <div class="tp__config-view__header-tools">
                    <TextButton
                        name="plugin_settings_back"
                        class="primary"
                        icon="ChevronLeft"
                        title={translate.t("LABEL.BACK")}
                        onclick={handle_back}
                    />
                    if can_edit {
                        <TextButton
                            name="plugin_settings_edit"
                            class={if *edit_mode { "secondary" } else { "primary" }}
                            icon={if *edit_mode { "Unlocked" } else { "Locked" }}
                            title={if *edit_mode { translate.t("LABEL.EDIT") } else { translate.t("LABEL.VIEW") }}
                            disabled={editor.loading || editor.saving}
                            onclick={handle_toggle_edit}
                        />
                    }
                </div>
            </div>
            <LoadingIndicator loading={editor.loading || editor.saving} />
            <div class="tp__config-view__body tp__plugin-settings-panel__body">
                <Card class="tp__plugin-settings-panel__card">
                    <div class="tp__plugin-settings__body">{ body }</div>
                    if *edit_mode && can_edit {
                        <div class="tp__config-view__toolbar tp__form-page__toolbar">
                            <TextButton
                                class="secondary"
                                name="save_plugin_settings"
                                icon="Save"
                                title={translate.t("LABEL.SAVE")}
                                disabled={editor.saving || editor.loading}
                                onclick={handle_save}
                            />
                        </div>
                    }
                </Card>
            </div>
        </div>
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn baseline_settings_prefills_schema_defaults_without_overwriting_existing_values() {
        let schema = json!({
            "type": "object",
            "properties": {
                "timezone": { "type": "string", "default": "UTC" },
                "days_ahead": { "type": "integer", "default": 3 }
            }
        });
        let saved = json!({ "timezone": "Europe/Berlin" });
        let baseline = baseline_settings(Some(&schema), &saved);
        assert_eq!(baseline, json!({ "timezone": "Europe/Berlin", "days_ahead": 3 }));
        assert_eq!(baseline_settings(None, &saved), saved);
    }

    #[test]
    fn settings_dirty_compares_against_prefilled_baseline() {
        let schema = json!({
            "type": "object",
            "properties": {
                "timezone": { "type": "string", "default": "UTC" }
            }
        });
        let baseline = baseline_settings(Some(&schema), &json!({}));
        assert!(!settings_dirty(&baseline, &json!({ "timezone": "UTC" })));
        assert!(settings_dirty(&baseline, &json!({ "timezone": "Europe/Berlin" })));
    }
}
