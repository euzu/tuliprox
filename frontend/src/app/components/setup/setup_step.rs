use super::{
    setup_easy::{easy_fits, KeptSourceFields},
    setup_helpers::switch_setup_mode,
    step_api_users::ApiUsersStep,
    step_config::ConfigStep,
    step_easy_player::EasyPlayerStep,
    step_easy_source::EasySourceStep,
    step_finish::FinishStep,
    step_plugins::PluginsStep,
    step_sources::SourcesStep,
    step_welcome::WelcomeStep,
    SetupConfigFormState, SetupContext, SetupMode, SetupStep,
};
use crate::{
    app::{
        components::{use_plugin_ui, Panel},
        ConfigContext,
    },
    i18n::use_translation,
};
use shared::{model::PluginSlotDto, utils::Internable};
use yew::prelude::*;

#[component]
pub fn Setup() -> Html {
    let translate = use_translation();
    let config_ctx = use_context::<ConfigContext>().expect("ConfigContext not found");

    let mode = use_state(|| SetupMode::Easy);
    let active_step = use_state(|| SetupStep::Welcome);
    let max_unlocked_step = use_state(|| SetupStep::Welcome);
    let setup_username = use_state(|| "admin".to_string());
    let setup_password = use_state(String::new);
    let setup_password_repeat = use_state(String::new);
    let config_forms = use_state(SetupConfigFormState::default);
    let sources = use_state(|| config_ctx.config.as_ref().map_or_else(Default::default, |cfg| cfg.sources.clone()));
    let api_users = use_state(|| config_ctx.api_proxy.as_ref().map_or_else(Vec::new, |cfg| cfg.user.clone()));
    let is_submitting = use_state(|| false);
    let is_completed = use_state(|| false);
    let submit_error = use_state(|| None::<String>);
    let kept_source_fields = use_mut_ref(KeptSourceFields::default);
    // The plugin step exists only while some plugin contributes a wizard step.
    let plugin_step = use_plugin_ui().is_some_and(|ui| ui.has_contributions(PluginSlotDto::SetupWizardStep));

    {
        let active_step = active_step.clone();
        let max_unlocked_step = max_unlocked_step.clone();
        use_effect_with(plugin_step, move |plugin_step| {
            // A plugin that went away takes its step with it: do not stay on a step that is gone.
            if !*plugin_step {
                if *active_step == SetupStep::Plugins {
                    active_step.set(SetupStep::Finish);
                }
                if *max_unlocked_step == SetupStep::Plugins {
                    max_unlocked_step.set(SetupStep::Finish);
                }
            }
        });
    }

    {
        let sources = sources.clone();
        use_effect_with(config_ctx.config.clone(), move |cfg| {
            if let Some(app_cfg) = cfg {
                if sources.inputs.is_empty() && sources.sources.is_empty() {
                    sources.set(app_cfg.sources.clone());
                }
            }
            || ()
        });
    }

    {
        let api_users = api_users.clone();
        use_effect_with(config_ctx.api_proxy.clone(), move |api_proxy_cfg| {
            if let Some(api_proxy) = api_proxy_cfg {
                if api_users.is_empty() {
                    api_users.set(api_proxy.user.clone());
                }
            }
            || ()
        });
    }

    let handle_sidebar_nav = {
        let active_step = active_step.clone();
        let max_unlocked_step = max_unlocked_step.clone();
        let is_submitting = is_submitting.clone();
        let is_completed = is_completed.clone();
        Callback::from(move |target_step: SetupStep| {
            if !*is_submitting && !*is_completed && target_step.index() <= max_unlocked_step.index() {
                active_step.set(target_step);
            }
        })
    };

    let context = SetupContext {
        mode: mode.clone(),
        active_step: active_step.clone(),
        max_unlocked_step: max_unlocked_step.clone(),
        setup_username: setup_username.clone(),
        setup_password: setup_password.clone(),
        setup_password_repeat: setup_password_repeat.clone(),
        config_forms: config_forms.clone(),
        sources: sources.clone(),
        api_users: api_users.clone(),
        plugin_step,
        is_submitting: is_submitting.clone(),
        is_completed: is_completed.clone(),
        submit_error: submit_error.clone(),
        kept_source_fields: kept_source_fields.clone(),
    };

    {
        // An existing configuration can hold more than the short forms show.
        let context = context.clone();
        use_effect_with(easy_fits(&sources, &api_users), move |fits| {
            if !*fits {
                switch_setup_mode(&context, SetupMode::Expert);
            }
        });
    }

    let step = *active_step;
    let value = step.intern();
    let active_panel = match step {
        SetupStep::Welcome => html! {
            <Panel value={value.clone()} active={value.clone()}>
                <WelcomeStep/>
            </Panel>
        },
        SetupStep::EasySource => html! {
            <Panel value={value.clone()} active={value.clone()}>
                <EasySourceStep/>
            </Panel>
        },
        SetupStep::EasyPlayer => html! {
            <Panel value={value.clone()} active={value.clone()}>
                <EasyPlayerStep/>
            </Panel>
        },
        SetupStep::Sources => html! {
            <Panel value={value.clone()} active={value.clone()}>
                <SourcesStep/>
            </Panel>
        },
        SetupStep::ApiUsers => html! {
            <Panel value={value.clone()} active={value.clone()}>
                <ApiUsersStep/>
            </Panel>
        },
        SetupStep::Plugins => html! {
            <Panel value={value.clone()} active={value.clone()}>
                <PluginsStep/>
            </Panel>
        },
        SetupStep::Finish => html! {
            <Panel value={value.clone()} active={value.clone()}>
                <FinishStep/>
            </Panel>
        },
        config_step => html! {
            <Panel value={value.clone()} active={value.clone()}>
                <ConfigStep step={config_step}/>
            </Panel>
        },
    };

    html! {
        <ContextProvider<SetupContext> context={context}>
            <div class="tp__setup-assistant">
                <aside class="tp__setup-sidebar">
                    <div class="tp__setup-sidebar__title">{translate.t("SETUP.LABEL.STEPS")}</div>
                    <ol class="tp__setup-sidebar__list">
                        {
                            for SetupStep::visible(*mode, plugin_step).into_iter().enumerate().map(|(index, step)| {
                                let is_active = step == *active_step;
                                let is_unlocked = step.index() <= max_unlocked_step.index();
                                let onclick = {
                                    let handle_sidebar_nav = handle_sidebar_nav.clone();
                                    Callback::from(move |_| handle_sidebar_nav.emit(step))
                                };
                                html! {
                                    <li class="tp__setup-sidebar__item-wrap">
                                        <button
                                            class={classes!(
                                                "tp__setup-sidebar__item",
                                                if is_active { Some("active") } else { None },
                                                if is_unlocked { Some("unlocked") } else { Some("locked") },
                                            )}
                                            disabled={!is_unlocked}
                                            onclick={onclick}
                                        >
                                            <span class="tp__setup-sidebar__index">{index + 1}</span>
                                            <span class="tp__setup-sidebar__label">{translate.t(step.title_key())}</span>
                                        </button>
                                    </li>
                                }
                            })
                        }
                    </ol>
                </aside>
                <div class="tp__setup-content">
                    {active_panel}
                </div>
            </div>
        </ContextProvider<SetupContext>>
    }
}
