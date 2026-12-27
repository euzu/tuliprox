use super::{
    setup_easy::{easy_target_name, is_loopback_host, EasyPlayerForm, ServerAddressForm},
    setup_helpers::{
        move_to_next_step, move_to_previous_step, page_location, prepare_setup_config, setup_api_proxy_dto,
    },
    ModeSwitchButton,
};
use crate::{
    app::{
        components::{
            config::ConfigForm, input::Input, Card, NoSubmitForm, RadioButtonGroup, SetupContext, SetupStep, TextButton,
        },
        ConfigContext,
    },
    hooks::use_service_context,
    i18n::use_translation,
};
use std::rc::Rc;
use yew::prelude::*;

fn location_defaults() -> ServerAddressForm {
    let location = page_location();
    ServerAddressForm::from_location_parts(&location.protocol, &location.host, &location.port)
}

/// Whether the user has entered a server address, here or in Expert mode.
fn address_entered(setup_ctx: &SetupContext) -> bool {
    matches!(&setup_ctx.config_forms.slots.api_proxy, Some(ConfigForm::ApiProxy(true, api_proxy)) if !api_proxy.server.is_empty())
}

fn read_form(setup_ctx: &SetupContext, config_ctx: &ConfigContext) -> EasyPlayerForm {
    let api_proxy = setup_api_proxy_dto(config_ctx, &setup_ctx.config_forms);
    // An entered address stays as it is, also with an empty port.
    let defaults = if address_entered(setup_ctx) { ServerAddressForm::default() } else { location_defaults() };
    EasyPlayerForm::from_dtos(&setup_ctx.api_users, Some(&api_proxy), &defaults)
}

/// Writes the whole form into the api users and the api proxy form. Nothing else changes.
fn write_form(setup_ctx: &SetupContext, config_ctx: &ConfigContext, form: &EasyPlayerForm) {
    let mut api_users = (*setup_ctx.api_users).clone();
    let mut api_proxy = setup_api_proxy_dto(config_ctx, &setup_ctx.config_forms);
    form.write_to(easy_target_name(&setup_ctx.sources), &mut api_users, &mut api_proxy);
    setup_ctx.api_users.set(api_users);
    let mut form_state = (*setup_ctx.config_forms).clone();
    form_state.update_form(ConfigForm::ApiProxy(true, api_proxy));
    setup_ctx.config_forms.set(form_state);
}

#[component]
pub fn EasyPlayerStep() -> Html {
    let translate = use_translation();
    let setup_ctx = use_context::<SetupContext>().expect("Setup context not found");
    let config_ctx = use_context::<ConfigContext>().expect("ConfigContext not found");
    let services = use_service_context();

    let form = read_form(&setup_ctx, &config_ctx);
    let form_valid = form.is_valid();

    // A player user that does not exist yet gets the default name and a generated
    // password, and a missing server entry the address of this page. Once only.
    {
        let setup_ctx = setup_ctx.clone();
        let config_ctx = config_ctx.clone();
        let seeded = use_mut_ref(|| false);
        use_effect_with((), move |()| {
            if !*seeded.borrow() {
                *seeded.borrow_mut() = true;
                let mut form = read_form(&setup_ctx, &config_ctx);
                if !EasyPlayerForm::has_credential(&setup_ctx.api_users) {
                    let api_proxy = setup_api_proxy_dto(&config_ctx, &setup_ctx.config_forms);
                    let password = api_proxy.credential_generation.generate_password();
                    let page = if address_entered(&setup_ctx) { form.server.clone() } else { location_defaults() };
                    form = EasyPlayerForm::new_player(password, &page, form);
                }
                if !EasyPlayerForm::has_credential(&setup_ctx.api_users)
                    || setup_api_proxy_dto(&config_ctx, &setup_ctx.config_forms).server.is_empty()
                {
                    write_form(&setup_ctx, &config_ctx, &form);
                }
            }
            || ()
        });
    }

    let apply_form = {
        let setup_ctx = setup_ctx.clone();
        let config_ctx = config_ctx.clone();
        Callback::from(move |edited: EasyPlayerForm| write_form(&setup_ctx, &config_ctx, &edited))
    };

    let edit_field = {
        let apply_form = apply_form.clone();
        let form = form.clone();
        move |mutate: fn(&mut EasyPlayerForm, String)| {
            let apply_form = apply_form.clone();
            let current = form.clone();
            Callback::from(move |value: String| {
                let mut next = current.clone();
                mutate(&mut next, value);
                apply_form.emit(next);
            })
        }
    };

    let handle_protocol_select = {
        let apply_form = apply_form.clone();
        let form = form.clone();
        Callback::from(move |selected: Rc<Vec<String>>| {
            if let Some(protocol) = selected.first() {
                let mut edited = form.clone();
                edited.server.protocol = protocol.clone();
                apply_form.emit(edited);
            }
        })
    };

    let handle_generate_password = {
        let setup_ctx = setup_ctx.clone();
        let config_ctx = config_ctx.clone();
        let form = form.clone();
        Callback::from(move |_| {
            let api_proxy = setup_api_proxy_dto(&config_ctx, &setup_ctx.config_forms);
            let mut edited = form.clone();
            edited.password = api_proxy.credential_generation.generate_password();
            write_form(&setup_ctx, &config_ctx, &edited);
        })
    };

    let handle_previous = {
        let setup_ctx = setup_ctx.clone();
        Callback::from(move |_| move_to_previous_step(&setup_ctx, SetupStep::EasyPlayer))
    };

    let handle_next = {
        let setup_ctx = setup_ctx.clone();
        let config_ctx = config_ctx.clone();
        let services = services.clone();
        let form = form.clone();
        Callback::from(move |_| {
            write_form(&setup_ctx, &config_ctx, &form);
            match prepare_setup_config(&config_ctx, &setup_ctx, &services, true, true) {
                Ok(_) => {
                    setup_ctx.submit_error.set(None);
                    move_to_next_step(&setup_ctx, SetupStep::EasyPlayer);
                }
                Err(message) => services.toastr.error(message),
            }
        })
    };

    let protocol_options = Rc::new(vec!["http".to_string(), "https".to_string()]);
    let protocol_selected = Rc::new(vec![form.server.protocol.trim().trim_end_matches(':').to_ascii_lowercase()]);

    html! {
        <div class="tp__setup__step tp__setup__step-easy-player">
            <Card>
                <div class="tp__config-view__header">
                    <h1>{translate.t(SetupStep::EasyPlayer.title_key())}</h1>
                </div>
                <div class="tp__config-view__body">
                    <div class="tp__webui-config-view__info tp__config-view-page__info">
                        <span class="info">{setup_ctx.step_message(&translate, SetupStep::EasyPlayer)}</span>
                    </div>
                    <NoSubmitForm>
                        <Input
                            name="setup_easy_player_username"
                            label={Some(translate.t("LABEL.USERNAME"))}
                            value={form.username.clone()}
                            on_change={Some(edit_field(|form, value| form.username = value))}
                        />
                        <div class="tp__setup__easy-field-row">
                            <Input
                                name="setup_easy_player_password"
                                label={Some(translate.t("LABEL.PASSWORD"))}
                                hidden={true}
                                value={form.password.clone()}
                                on_change={Some(edit_field(|form, value| form.password = value))}
                            />
                            <TextButton
                                name="setup_easy_player_generate_password"
                                icon="Refresh"
                                title={translate.t("SETUP.LABEL.GENERATE_PASSWORD")}
                                onclick={handle_generate_password}
                            />
                        </div>
                        <div class="tp__setup__easy-field">
                            <span class="tp__setup__easy-field-label">{translate.t("SETUP.LABEL.SERVER_ADDRESS")}</span>
                            <RadioButtonGroup
                                options={protocol_options}
                                selected={protocol_selected}
                                on_select={handle_protocol_select}
                            />
                        </div>
                        <Input
                            name="setup_easy_player_host"
                            label={Some(translate.t("LABEL.HOST"))}
                            value={form.server.host.clone()}
                            on_change={Some(edit_field(|form, value| form.server.host = value))}
                        />
                        if is_loopback_host(&form.server.host) {
                            <div class="tp__setup__address-hint" role="status">
                                {translate.t("SETUP.MSG.LOCAL_ADDRESS_HINT")}
                            </div>
                        }
                        <Input
                            name="setup_easy_player_port"
                            label={Some(translate.t("LABEL.PORT"))}
                            value={form.server.port.clone()}
                            on_change={Some(edit_field(|form, value| form.server.port = value))}
                        />
                    </NoSubmitForm>
                </div>
                <div class="tp__config-view__toolbar tp__form-page__toolbar">
                    <ModeSwitchButton />
                    <TextButton
                        name="setup_easy_player_previous"
                        icon="ArrowLeft"
                        title={translate.t("SETUP.LABEL.BACK")}
                        onclick={handle_previous}
                    />
                    <TextButton
                        class="primary"
                        name="setup_easy_player_next"
                        icon="ArrowRight"
                        title={setup_ctx.next_title(&translate, SetupStep::EasyPlayer)}
                        disabled={!form_valid}
                        onclick={handle_next}
                    />
                </div>
            </Card>
        </div>
    }
}
