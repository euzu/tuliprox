use super::{
    setup_easy::{format_expiry_date, EasySourceForm, EasySourceKind},
    setup_helpers::{move_to_next_step, move_to_previous_step, prepare_setup_config},
    ModeSwitchButton,
};
use crate::{
    app::{
        components::{input::Input, Card, NoSubmitForm, RadioButtonGroup, SetupContext, SetupStep, TextButton},
        ConfigContext,
    },
    hooks::use_service_context,
    i18n::{use_translation, YewI18n},
    model::EventMessage,
    services::{clear_setup_token, SetupSourceTestError},
};
use shared::model::{SetupSourceTestResult, SourcesConfigDto};
use std::rc::Rc;
use yew::{platform::spawn_local, prelude::*};

#[derive(Clone, PartialEq)]
enum SourceTestResult {
    Answered(SetupSourceTestResult, Option<i64>),
    AlreadyRunning,
}

/// The shown answer of a source test. It belongs to the form values it was sent with.
#[derive(Clone, PartialEq)]
struct SourceTestOutcome {
    form: EasySourceForm,
    result: SourceTestResult,
}

impl SourceTestOutcome {
    fn text(&self, translate: &YewI18n) -> String {
        match self.result {
            SourceTestResult::AlreadyRunning => translate.t("SETUP.MSG.SOURCE_TEST_ALREADY_RUNNING"),
            SourceTestResult::Answered(SetupSourceTestResult::Ok, Some(expires_at)) => {
                let date = format_expiry_date(expires_at);
                if date.is_empty() {
                    translate.t("SETUP.MSG.SOURCE_TEST_OK")
                } else {
                    translate.t("SETUP.MSG.SOURCE_TEST_OK_EXPIRES").replace("{date}", &date)
                }
            }
            SourceTestResult::Answered(SetupSourceTestResult::Ok, None) => translate.t("SETUP.MSG.SOURCE_TEST_OK"),
            SourceTestResult::Answered(SetupSourceTestResult::WrongLogin, _) => {
                translate.t("SETUP.MSG.SOURCE_TEST_WRONG_LOGIN")
            }
            SourceTestResult::Answered(SetupSourceTestResult::AccountExpired, _) => {
                translate.t("SETUP.MSG.SOURCE_TEST_ACCOUNT_EXPIRED")
            }
            SourceTestResult::Answered(SetupSourceTestResult::AccountDisabled, _) => {
                translate.t("SETUP.MSG.SOURCE_TEST_ACCOUNT_DISABLED")
            }
            SourceTestResult::Answered(SetupSourceTestResult::NotReachable, _) => {
                translate.t("SETUP.MSG.SOURCE_TEST_NOT_REACHABLE")
            }
            SourceTestResult::Answered(SetupSourceTestResult::Timeout, _) => {
                translate.t("SETUP.MSG.SOURCE_TEST_TIMEOUT")
            }
            SourceTestResult::Answered(SetupSourceTestResult::NotAPlaylist, _) => {
                translate.t("SETUP.MSG.SOURCE_TEST_NOT_A_PLAYLIST")
            }
            SourceTestResult::Answered(SetupSourceTestResult::InvalidAddress, _) => {
                translate.t("SETUP.MSG.SOURCE_TEST_INVALID_ADDRESS")
            }
        }
    }

    fn is_ok(&self) -> bool { matches!(self.result, SourceTestResult::Answered(SetupSourceTestResult::Ok, _)) }
}

fn kind_value(kind: EasySourceKind) -> String {
    match kind {
        EasySourceKind::Xtream => "xtream".to_string(),
        EasySourceKind::M3u => "m3u".to_string(),
        EasySourceKind::Stalker => "stalker".to_string(),
    }
}

fn kind_from_value(value: &str) -> EasySourceKind {
    match value {
        "m3u" => EasySourceKind::M3u,
        "stalker" => EasySourceKind::Stalker,
        _ => EasySourceKind::Xtream,
    }
}

#[component]
pub fn EasySourceStep() -> Html {
    let translate = use_translation();
    let setup_ctx = use_context::<SetupContext>().expect("Setup context not found");
    let config_ctx = use_context::<ConfigContext>().expect("ConfigContext not found");
    let services = use_service_context();

    let test_counter = use_state(|| 0u64);
    let test_running = use_state(|| false);
    let test_outcome = use_state(|| None::<SourceTestOutcome>);
    let form = EasySourceForm::from_sources(&setup_ctx.sources);
    let form_valid = form.is_valid();

    // Every edit writes the form into the sources DTO, clears the shown test result
    // and invalidates an answer that is still on its way.
    let apply_sources = {
        let setup_ctx = setup_ctx.clone();
        let test_counter = test_counter.clone();
        let test_running = test_running.clone();
        let test_outcome = test_outcome.clone();
        Callback::from(move |sources: SourcesConfigDto| {
            setup_ctx.sources.set(sources);
            test_counter.set(*test_counter + 1);
            test_running.set(false);
            test_outcome.set(None);
        })
    };
    let apply_form = {
        let setup_ctx = setup_ctx.clone();
        let apply_sources = apply_sources.clone();
        Callback::from(move |edited: EasySourceForm| {
            let mut sources = (*setup_ctx.sources).clone();
            edited.write_to_sources(&mut sources);
            apply_sources.emit(sources);
        })
    };

    let edit_field = {
        let apply_form = apply_form.clone();
        let form = form.clone();
        move |mutate: fn(&mut EasySourceForm, String)| {
            let apply_form = apply_form.clone();
            let current = form.clone();
            Callback::from(move |value: String| {
                let mut next = current.clone();
                mutate(&mut next, value);
                apply_form.emit(next);
            })
        }
    };

    let handle_kind_select = {
        let setup_ctx = setup_ctx.clone();
        Callback::from(move |selected: Rc<Vec<String>>| {
            if let Some(value) = selected.first() {
                let mut sources = (*setup_ctx.sources).clone();
                EasySourceForm::switch_kind(
                    &mut sources,
                    kind_from_value(value),
                    &mut setup_ctx.kept_source_fields.borrow_mut(),
                );
                apply_sources.emit(sources);
            }
        })
    };

    let handle_test = {
        let setup_ctx = setup_ctx.clone();
        let services = services.clone();
        let test_counter = test_counter.clone();
        let test_running = test_running.clone();
        let test_outcome = test_outcome.clone();
        let form = form.clone();
        Callback::from(move |_| {
            if *test_running || !form.is_valid() {
                return;
            }
            let request_id = *test_counter + 1;
            test_counter.set(request_id);
            test_running.set(true);
            test_outcome.set(None);

            let input = form.input_for_sources(&setup_ctx.sources);
            let sent_form = form.clone();
            let services = services.clone();
            let test_counter = test_counter.clone();
            let test_running = test_running.clone();
            let test_outcome = test_outcome.clone();
            spawn_local(async move {
                let result = match services.setup.test_source(input).await {
                    Ok(response) => SourceTestResult::Answered(response.result, response.expires_at),
                    Err(SetupSourceTestError::AlreadyRunning) => SourceTestResult::AlreadyRunning,
                    Err(SetupSourceTestError::Unauthorized) => {
                        clear_setup_token();
                        services.event.broadcast(EventMessage::Unauthorized);
                        SourceTestResult::Answered(SetupSourceTestResult::NotReachable, None)
                    }
                    Err(SetupSourceTestError::RequestFailed) => {
                        SourceTestResult::Answered(SetupSourceTestResult::NotReachable, None)
                    }
                };
                // An answer for older form values is dropped.
                if *test_counter == request_id {
                    test_running.set(false);
                    test_outcome.set(Some(SourceTestOutcome { form: sent_form, result }));
                }
            });
        })
    };

    let handle_previous = {
        let setup_ctx = setup_ctx.clone();
        Callback::from(move |_| move_to_previous_step(&setup_ctx, SetupStep::EasySource))
    };

    let handle_next = {
        let setup_ctx = setup_ctx.clone();
        let config_ctx = config_ctx.clone();
        let services = services.clone();
        Callback::from(move |_| match prepare_setup_config(&config_ctx, &setup_ctx, &services, false, true) {
            Ok(_) => {
                setup_ctx.submit_error.set(None);
                move_to_next_step(&setup_ctx, SetupStep::EasySource);
            }
            Err(message) => services.toastr.error(message),
        })
    };

    let kind_options = Rc::new(vec![
        kind_value(EasySourceKind::Xtream),
        kind_value(EasySourceKind::M3u),
        kind_value(EasySourceKind::Stalker),
    ]);
    let kind_labels = Rc::new(vec![
        translate.t("SETUP.LABEL.SOURCE_XTREAM"),
        translate.t("SETUP.LABEL.SOURCE_M3U"),
        translate.t("SETUP.LABEL.SOURCE_STALKER"),
    ]);
    let kind_selected = Rc::new(vec![kind_value(form.kind)]);

    let outcome_text = test_outcome
        .as_ref()
        .filter(|outcome| outcome.form == form)
        .map(|outcome| (outcome.text(&translate), outcome.is_ok()));

    html! {
        <div class="tp__setup__step tp__setup__step-easy-source">
            <Card>
                <div class="tp__config-view__header">
                    <h1>{translate.t(SetupStep::EasySource.title_key())}</h1>
                </div>
                <div class="tp__config-view__body">
                    <div class="tp__webui-config-view__info tp__config-view-page__info">
                        <span class="info">{setup_ctx.step_message(&translate, SetupStep::EasySource)}</span>
                    </div>
                    <NoSubmitForm>
                        <div class="tp__setup__easy-field">
                            <span class="tp__setup__easy-field-label">{translate.t("SETUP.LABEL.SOURCE_TYPE")}</span>
                            <RadioButtonGroup
                                options={kind_options}
                                labels={Some(kind_labels)}
                                selected={kind_selected}
                                on_select={handle_kind_select}
                            />
                        </div>
                        <Input
                            name="setup_easy_source_url"
                            label={Some(translate.t("SETUP.LABEL.ADDRESS"))}
                            value={form.url.clone()}
                            on_change={Some(edit_field(|form, value| form.url = value))}
                        />
                        if form.kind != EasySourceKind::M3u {
                            <Input
                                name="setup_easy_source_username"
                                label={Some(translate.t("LABEL.USERNAME"))}
                                value={form.username.clone()}
                                on_change={Some(edit_field(|form, value| form.username = value))}
                            />
                            <Input
                                name="setup_easy_source_password"
                                label={Some(translate.t("LABEL.PASSWORD"))}
                                hidden={true}
                                value={form.password.clone()}
                                on_change={Some(edit_field(|form, value| form.password = value))}
                            />
                        }
                        if form.kind == EasySourceKind::Stalker {
                            <Input
                                name="setup_easy_source_mac_address"
                                label={Some(translate.t("LABEL.STALKER_MAC_ADDRESS"))}
                                value={form.mac_address.clone()}
                                on_change={Some(edit_field(|form, value| form.mac_address = value))}
                            />
                        }
                        <Input
                            name="setup_easy_source_epg_url"
                            label={Some(translate.t("SETUP.LABEL.GUIDE_ADDRESS"))}
                            value={form.epg_url.clone()}
                            on_change={Some(edit_field(|form, value| form.epg_url = value))}
                        />
                    </NoSubmitForm>
                </div>
                <div class="tp__config-view__toolbar tp__form-page__toolbar">
                    <ModeSwitchButton />
                    <TextButton
                        name="setup_easy_source_previous"
                        icon="ArrowLeft"
                        title={translate.t("SETUP.LABEL.BACK")}
                        onclick={handle_previous}
                    />
                    <div class="tp__setup__test-row">
                        <TextButton
                            name="setup_source_test"
                            icon="CheckMark"
                            title={translate.t("SETUP.LABEL.TEST_SOURCE")}
                            disabled={*test_running || !form_valid}
                            onclick={handle_test}
                        />
                        if let Some((text, is_ok)) = outcome_text {
                            <span class={classes!("tp__setup__test-result", if is_ok { "is-ok" } else { "is-error" })}>{text}</span>
                        }
                    </div>
                    <TextButton
                        class="primary"
                        name="setup_easy_source_next"
                        icon="ArrowRight"
                        title={setup_ctx.next_title(&translate, SetupStep::EasySource)}
                        disabled={!form_valid}
                        onclick={handle_next}
                    />
                </div>
            </Card>
        </div>
    }
}
