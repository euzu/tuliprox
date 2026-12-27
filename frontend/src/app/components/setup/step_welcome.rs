use super::{
    setup_easy::easy_fits,
    setup_helpers::{move_to_next_step, switch_setup_mode, validate_credentials},
};
use crate::{
    app::components::{input::Input, Card, NoSubmitForm, SetupContext, SetupMode, SetupStep, TextButton},
    hooks::use_service_context,
    i18n::use_translation,
};
use yew::prelude::*;

const LABEL_SETUP_WELCOME: &str = "SETUP.LABEL.WELCOME";
const LABEL_SETUP_WEBUI_USERNAME: &str = "SETUP.LABEL.WEBUI_USERNAME";
const LABEL_SETUP_WEBUI_PASSWORD: &str = "SETUP.LABEL.WEBUI_PASSWORD";
const LABEL_SETUP_WEBUI_PASSWORD_REPEAT: &str = "SETUP.LABEL.WEBUI_PASSWORD_REPEAT";

#[component]
pub fn WelcomeStep() -> Html {
    let setup_ctx = use_context::<SetupContext>().expect("Setup context not found");
    let services = use_service_context();
    let translate = use_translation();

    let handle_next = {
        let setup_ctx = setup_ctx.clone();
        let services = services.clone();
        let translate = translate.clone();
        Callback::from(move |_| {
            let username = setup_ctx.setup_username.trim().to_string();
            let password = (*setup_ctx.setup_password).clone();
            let password_repeat = (*setup_ctx.setup_password_repeat).clone();

            if let Err(err) = validate_credentials(&username, &password, Some(&password_repeat)) {
                services.toastr.error(translate.t(err.i18n_key()));
                return;
            }

            setup_ctx.setup_username.set(username);
            setup_ctx.submit_error.set(None);
            move_to_next_step(&setup_ctx, SetupStep::Welcome);
        })
    };
    let select_easy = {
        let setup_ctx = setup_ctx.clone();
        Callback::from(move |_| switch_setup_mode(&setup_ctx, SetupMode::Easy))
    };
    let select_expert = {
        let setup_ctx = setup_ctx.clone();
        Callback::from(move |_| switch_setup_mode(&setup_ctx, SetupMode::Expert))
    };
    let step_message = setup_ctx.step_message(&translate, SetupStep::Welcome);
    let next_title = setup_ctx.next_title(&translate, SetupStep::Welcome);
    let mode = *setup_ctx.mode;
    let easy_offered = easy_fits(&setup_ctx.sources, &setup_ctx.api_users);

    html! {
        <div class="tp__setup__step tp__setup__step-welcome">
            <Card>
                <div class="tp__config-view__header">
                    <h1>{translate.t(LABEL_SETUP_WELCOME)}</h1>
                </div>
                <div class="tp__config-view__body">
                    <div class="tp__webui-config-view__info tp__config-view-page__info">
                        <span class="info">
                            {step_message}
                        </span>
                    </div>
                    <div class="tp__setup__mode-cards">
                        <Card class={classes!("tp__setup__mode-card", (mode == SetupMode::Easy).then_some("active"))}>
                            <h2>{translate.t("SETUP.LABEL.EASY")}</h2>
                            <p>{translate.t(if easy_offered { "SETUP.MSG.EASY_MODE_DESC" } else { "SETUP.MSG.EASY_MODE_TOO_SMALL" })}</p>
                            <TextButton
                                name="setup_mode_easy"
                                title={translate.t("SETUP.LABEL.EASY")}
                                aria_pressed={Some((mode == SetupMode::Easy).to_string())}
                                disabled={!easy_offered}
                                onclick={select_easy}
                            />
                        </Card>
                        <Card class={classes!("tp__setup__mode-card", (mode == SetupMode::Expert).then_some("active"))}>
                            <h2>{translate.t("SETUP.LABEL.EXPERT")}</h2>
                            <p>{translate.t("SETUP.MSG.EXPERT_MODE_DESC")}</p>
                            <TextButton
                                name="setup_mode_expert"
                                title={translate.t("SETUP.LABEL.EXPERT")}
                                aria_pressed={Some((mode == SetupMode::Expert).to_string())}
                                onclick={select_expert}
                            />
                        </Card>
                    </div>
                    <div class="tp__config-view-page">
                    <NoSubmitForm>
                        <Input
                            name="setup_username"
                            field_id={Some("SETUP.USERNAME".to_string())}
                            label={Some(translate.t(LABEL_SETUP_WEBUI_USERNAME).clone())}
                            value={(*setup_ctx.setup_username).clone()}
                            on_change={Some({
                                let setup_ctx = setup_ctx.clone();
                                Callback::from(move |value: String| setup_ctx.setup_username.set(value))
                            })}
                        />
                        <Input
                            name="setup_password"
                            field_id={Some("SETUP.PASSWORD".to_string())}
                            label={Some(translate.t(LABEL_SETUP_WEBUI_PASSWORD).clone())}
                            hidden={true}
                            value={(*setup_ctx.setup_password).clone()}
                            on_change={Some({
                                let setup_ctx = setup_ctx.clone();
                                Callback::from(move |value: String| setup_ctx.setup_password.set(value))
                            })}
                        />
                        <Input
                            name="setup_password_repeat"
                            field_id={Some("SETUP.PASSWORD_REPEAT".to_string())}
                            label={Some(translate.t(LABEL_SETUP_WEBUI_PASSWORD_REPEAT).clone())}
                            hidden={true}
                            value={(*setup_ctx.setup_password_repeat).clone()}
                            on_change={Some({
                                let setup_ctx = setup_ctx.clone();
                                Callback::from(move |value: String| setup_ctx.setup_password_repeat.set(value))
                            })}
                        />
                    </NoSubmitForm>
                    </div>
                </div>
                <div class="tp__config-view__toolbar tp__form-page__toolbar">
                    <TextButton
                            class="primary"
                            name="setup_welcome_next"
                            icon="ArrowRight"
                            title={next_title}
                            onclick={handle_next}
                        />
                    </div>
            </Card>
        </div>
    }
}
