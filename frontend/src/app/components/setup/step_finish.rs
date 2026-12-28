use super::{
    setup_easy::{
        player_data_from_config, player_data_of_first_user, web_address_after_setup, DailyUpdateTime, PlayerData,
        WebAddress,
    },
    setup_helpers::{
        build_setup_app_config, format_setup_error_message, move_to_previous_step, page_location, prepare_setup_config,
        setup_api_proxy_dto, validate_credentials,
    },
    ModeSwitchButton,
};
use crate::{
    app::{
        components::{Card, SetupContext, SetupMode, SetupStep, TextButton},
        ConfigContext,
    },
    hooks::{use_clipboard_copy, use_service_context},
    i18n::use_translation,
    services::{SetupCompleteRequestDto, SetupWebUserCredentialDto},
};
use futures::future::{select, Either};
use gloo_timers::future::TimeoutFuture;
use log::warn;
use shared::model::SourcesConfigDto;
use std::{cell::RefCell, future::Future, pin::pin, rc::Rc};
use yew::{platform::spawn_local, prelude::*};

const LABEL_SETUP_FINISH: &str = "SETUP.LABEL.FINISH_SETUP";
const LABEL_SETUP_BACK: &str = "SETUP.LABEL.BACK";
const LABEL_SETUP_WEBUI_USER: &str = "SETUP.LABEL.WEBUI_USER";
const LABEL_SETUP_API_USERS: &str = "SETUP.LABEL.API_USERS";
const LABEL_SETUP_SUBMITTING: &str = "SETUP.LABEL.SUBMITTING";
const MSG_SETUP_COMPLETE_SUCCESS: &str = "SETUP.MSG.COMPLETE_SUCCESS";
const HEALTHCHECK_ATTEMPTS: u32 = 60;
const HEALTHCHECK_DELAY_MS: u32 = 1000;
const HEALTHCHECK_REQUEST_TIMEOUT_MS: u32 = 2000;

/// What stands after the save, while the same process restarts as the normal server.
#[derive(Clone, Debug, PartialEq, Eq)]
enum FinishPoll {
    Idle,
    Waiting,
    Ready,
    DifferentAddress(String),
    TimedOut,
}

/// The result data of a finished setup, kept from the saved configuration.
#[derive(Clone, Debug, PartialEq, Eq)]
struct SubmittedSetup {
    player: Option<PlayerData>,
    web_address: WebAddress,
}

#[derive(Properties, Clone, PartialEq)]
struct CopyRowProps {
    label: String,
    value: String,
    name: String,
}

#[component]
fn CopyRow(props: &CopyRowProps) -> Html {
    let copy_to_clipboard = use_clipboard_copy();
    let translate = use_translation();
    let value = props.value.clone();
    let onclick = Callback::from(move |_| copy_to_clipboard.emit(value.clone()));
    html! {
        <div class="tp__setup__player-row">
            <strong>{format!("{}: ", props.label)}</strong>
            <span class="tp__setup__player-value">{props.value.clone()}</span>
            <TextButton name={props.name.clone()} icon="Clipboard" title={translate.t("LABEL.COPY")} onclick={onclick.clone()} />
        </div>
    }
}

/// The player data of the current DTOs, for a finish step that was mounted again after the save.
fn current_player_data(setup_ctx: &SetupContext, config_ctx: &ConfigContext) -> Option<PlayerData> {
    let api_proxy = setup_api_proxy_dto(config_ctx, &setup_ctx.config_forms);
    player_data_of_first_user(&api_proxy.server, &setup_ctx.api_users)
}

#[component]
pub fn FinishStep() -> Html {
    let setup_ctx = use_context::<SetupContext>().expect("Setup context not found");
    let config_ctx = use_context::<ConfigContext>().expect("ConfigContext not found");
    let services = use_service_context();
    let translate = use_translation();

    let poll = use_state(|| FinishPoll::Idle);
    let submitted = use_state(|| None::<SubmittedSetup>);
    let poll_cancelled = use_mut_ref(|| false);

    {
        let poll_cancelled = poll_cancelled.clone();
        use_effect_with((), move |()| move || *poll_cancelled.borrow_mut() = true);
    }

    let handle_previous = {
        let setup_ctx = setup_ctx.clone();
        Callback::from(move |_| {
            if !*setup_ctx.is_submitting && !*setup_ctx.is_completed {
                move_to_previous_step(&setup_ctx, SetupStep::Finish);
            }
        })
    };

    let update_time = use_state(DailyUpdateTime::random);
    let has_schedule = {
        let config = build_setup_app_config(&config_ctx, &setup_ctx.config_forms, SourcesConfigDto::default()).config;
        config.schedules.is_some_and(|schedules| !schedules.is_empty())
    };
    let daily_update = (*setup_ctx.mode == SetupMode::Easy && !has_schedule).then_some(*update_time);

    let handle_submit = {
        let setup_ctx = setup_ctx.clone();
        let config_ctx = config_ctx.clone();
        let services = services.clone();
        let translate = translate.clone();
        let poll = poll.clone();
        let submitted = submitted.clone();
        let poll_cancelled = poll_cancelled.clone();
        Callback::from(move |_| {
            if *setup_ctx.is_submitting || *setup_ctx.is_completed {
                return;
            }

            let username = setup_ctx.setup_username.trim().to_string();
            let password = (*setup_ctx.setup_password).clone();
            let password_repeat = (*setup_ctx.setup_password_repeat).clone();
            if let Err(err) = validate_credentials(&username, &password, Some(&password_repeat)) {
                services.toastr.error(translate.t(err.i18n_key()));
                return;
            }

            let mut app_config = match prepare_setup_config(&config_ctx, &setup_ctx, &services, true, true) {
                Ok(app_config) => app_config,
                Err(message) => {
                    services.toastr.error(message.clone());
                    setup_ctx.submit_error.set(Some(message));
                    return;
                }
            };

            if let Some(time) = daily_update {
                time.add_to(&mut app_config.config.schedules);
            }

            let location = page_location();
            let configured_path =
                app_config.config.web_ui.as_ref().and_then(|web_ui| web_ui.path.clone()).unwrap_or_default();
            // The setup server listens on the port of the configuration it handed out.
            let setup_port =
                config_ctx.config.as_ref().map_or(app_config.config.api.port, |draft| draft.config.api.port);
            let web_address =
                web_address_after_setup(&location, setup_port, app_config.config.api.port, &configured_path);
            let healthcheck_url = (!location.origin.is_empty()).then(|| format!("{}/healthcheck", location.origin));
            let snapshot = SubmittedSetup { player: player_data_from_config(&app_config), web_address };
            submitted.set(Some(snapshot.clone()));

            setup_ctx.submit_error.set(None);
            setup_ctx.is_submitting.set(true);

            let services = services.clone();
            let setup_ctx = setup_ctx.clone();
            let translate_for_submit = translate.clone();
            let poll = poll.clone();
            let poll_cancelled = poll_cancelled.clone();
            spawn_local(async move {
                let payload = SetupCompleteRequestDto {
                    app_config,
                    web_users: vec![SetupWebUserCredentialDto { username, password }],
                };

                match services.config.complete_setup(payload).await {
                    Ok(()) => {
                        setup_ctx.is_submitting.set(false);
                        setup_ctx.is_completed.set(true);
                        services.toastr.success(translate_for_submit.t(MSG_SETUP_COMPLETE_SUCCESS));
                        match snapshot.web_address {
                            WebAddress::Port(url) => poll.set(FinishPoll::DifferentAddress(url)),
                            WebAddress::Unchanged | WebAddress::Path(_) => match healthcheck_url {
                                Some(url) => {
                                    poll.set(FinishPoll::Waiting);
                                    let services = services.clone();
                                    let poll = poll.clone();
                                    let poll_cancelled = poll_cancelled.clone();
                                    spawn_local(async move {
                                        let next = poll_healthcheck_until_ready(
                                            HEALTHCHECK_ATTEMPTS,
                                            &poll_cancelled,
                                            || services.setup.healthcheck_status(&url),
                                            || TimeoutFuture::new(HEALTHCHECK_REQUEST_TIMEOUT_MS),
                                            || TimeoutFuture::new(HEALTHCHECK_DELAY_MS),
                                        )
                                        .await;
                                        if let Some(next) = next {
                                            poll.set(next);
                                        }
                                    });
                                }
                                None => poll.set(FinishPoll::TimedOut),
                            },
                        }
                    }
                    Err(err) => {
                        let message = format_setup_error_message(err.to_string());
                        setup_ctx.is_submitting.set(false);
                        setup_ctx.submit_error.set(Some(message.clone()));
                        services.toastr.error(message);
                    }
                }
            });
        })
    };

    let different_url = submitted.as_ref().and_then(|snapshot| match &snapshot.web_address {
        WebAddress::Unchanged => None,
        WebAddress::Path(url) | WebAddress::Port(url) => Some(url.clone()),
    });
    let handle_open_web_ui = {
        let different_url = different_url.clone();
        Callback::from(move |_| {
            let Some(window) = web_sys::window() else {
                return;
            };
            match &different_url {
                Some(url) => {
                    if let Err(err) = window.location().set_href(url) {
                        warn!("failed to open the new web UI address: {err:?}");
                    }
                }
                None => {
                    if let Err(err) = window.location().reload() {
                        warn!("failed to reload the page: {err:?}");
                    }
                }
            }
        })
    };

    let step = SetupStep::Finish;
    let step_message = setup_ctx.step_message(&translate, step);
    let player = submitted
        .as_ref()
        .and_then(|snapshot| snapshot.player.clone())
        .or_else(|| current_player_data(&setup_ctx, &config_ctx));
    // Also after the time is up: the server can still come up later.
    let show_player_data = matches!(*poll, FinishPoll::Ready | FinishPoll::DifferentAddress(_) | FinishPoll::TimedOut);

    html! {
        <div class="tp__setup__step tp__setup__step-finish">
            <Card>
                <div class="tp__config-view__header">
                    <h1>{translate.t(LABEL_SETUP_FINISH)}</h1>
                </div>
                <div class="tp__config-view__body">
                    <div class="tp__webui-config-view__info tp__config-view-page__info">
                        <span class="info">{step_message}</span>
                    </div>
                    <div class="tp__config-view-page__body">
                        <div>
                            <strong>{format!("{}: ", translate.t(LABEL_SETUP_WEBUI_USER))}</strong>
                            {setup_ctx.setup_username.as_str()}
                        </div>
                        <div>
                            <strong>{format!("{}: ", translate.t("LABEL.INPUTS"))}</strong>
                            {setup_ctx.sources.inputs.len()}
                        </div>
                        <div>
                            <strong>{format!("{}: ", translate.t("LABEL.SOURCES"))}</strong>
                            {setup_ctx.sources.sources.len()}
                        </div>
                        <div>
                            <strong>{format!("{}: ", translate.t(LABEL_SETUP_API_USERS))}</strong>
                            {setup_ctx.api_users.iter().map(|target_user| target_user.credentials.len()).sum::<usize>()}
                        </div>
                        if let Some(time) = daily_update {
                            <div class="tp__setup__daily-update">
                                <strong>{format!("{}: ", translate.t("SETUP.LABEL.DAILY_UPDATE"))}</strong>
                                {time.label()}
                            </div>
                        }
                        {
                            if let Some(err) = setup_ctx.submit_error.as_ref() {
                                html! {
                                    <div class="tp__webui-config-view__info tp__config-view-page__info">
                                        <span class="error">{err.clone()}</span>
                                    </div>
                                }
                            } else {
                                html! {}
                            }
                        }
                        {
                            if *poll == FinishPoll::Waiting {
                                html! {
                                    <div class="tp__webui-config-view__info tp__config-view-page__info">
                                        <span class="info">{translate.t("SETUP.MSG.WAITING_FOR_SERVER")}</span>
                                    </div>
                                }
                            } else if *poll == FinishPoll::TimedOut {
                                html! {
                                    <div class="tp__webui-config-view__info tp__config-view-page__info">
                                        <span class="error">{translate.t("SETUP.MSG.SERVER_NOT_READY_HINT")}</span>
                                    </div>
                                }
                            } else {
                                html! {}
                            }
                        }
                        {
                            match &*poll {
                                FinishPoll::DifferentAddress(url) => html! {
                                    <div class="tp__setup__new-address">
                                        <span>{translate.t("SETUP.MSG.NEW_WEB_ADDRESS")}</span>
                                        <a href={url.clone()}>{url.clone()}</a>
                                    </div>
                                },
                                _ => html! {},
                            }
                        }
                        {
                            if show_player_data {
                                match &player {
                                    Some(player) => html! {
                                        <div class="tp__setup__player-data">
                                            <h2>{translate.t("SETUP.LABEL.PLAYER_DATA")}</h2>
                                            <h3>{translate.t("SETUP.LABEL.XTREAM_ACCESS")}</h3>
                                            <CopyRow label={translate.t("LABEL.SERVER")} value={player.xtream_server.clone()} name="setup_finish_copy_xtream_server" />
                                            <CopyRow label={translate.t("LABEL.USERNAME")} value={player.username.clone()} name="setup_finish_copy_xtream_username" />
                                            <CopyRow label={translate.t("LABEL.PASSWORD")} value={player.password.clone()} name="setup_finish_copy_xtream_password" />
                                            <CopyRow label={translate.t("SETUP.LABEL.M3U_ADDRESS")} value={player.m3u_url.clone()} name="setup_finish_copy_m3u_url" />
                                            <CopyRow label={translate.t("SETUP.LABEL.GUIDE_ADDRESS")} value={player.guide_url.clone()} name="setup_finish_copy_guide_url" />
                                        </div>
                                    },
                                    None => html! {
                                        <div class="tp__webui-config-view__info tp__config-view-page__info">
                                            <span class="info">{translate.t(MSG_SETUP_COMPLETE_SUCCESS)}</span>
                                        </div>
                                    },
                                }
                            } else {
                                html! {}
                            }
                        }
                    </div>
                </div>
                <div class="tp__config-view__toolbar tp__form-page__toolbar">
                    <ModeSwitchButton />
                    <TextButton
                        name="setup_finish_previous"
                        icon="ArrowLeft"
                        title={translate.t(LABEL_SETUP_BACK)}
                        disabled={*setup_ctx.is_submitting || *setup_ctx.is_completed}
                        onclick={handle_previous}
                    />
                    {
                        if *setup_ctx.is_completed {
                            if show_player_data {
                                html! {
                                    <TextButton
                                        class="primary"
                                        name="setup_finish_open_web_ui"
                                        icon="ArrowRight"
                                        title={translate.t("SETUP.LABEL.OPEN_WEB_UI")}
                                        onclick={handle_open_web_ui}
                                    />
                                }
                            } else {
                                html! {}
                            }
                        } else {
                            html! {
                                <TextButton
                                    class="primary"
                                    name="setup_finish_submit"
                                    icon="Save"
                                    title={
                                        if *setup_ctx.is_submitting {
                                            translate.t(LABEL_SETUP_SUBMITTING)
                                        } else {
                                            translate.t(LABEL_SETUP_FINISH)
                                        }
                                    }
                                    disabled={*setup_ctx.is_submitting}
                                    onclick={handle_submit}
                                />
                            }
                        }
                    }
                </div>
            </Card>
        </div>
    }
}

async fn poll_healthcheck_until_ready<P, PFut, E, T, TFut, D, DFut>(
    attempts: u32,
    cancelled: &Rc<RefCell<bool>>,
    mut probe: P,
    mut request_timeout: T,
    mut delay: D,
) -> Option<FinishPoll>
where
    P: FnMut() -> PFut,
    PFut: Future<Output = Result<String, E>>,
    T: FnMut() -> TFut,
    TFut: Future<Output = ()>,
    D: FnMut() -> DFut,
    DFut: Future<Output = ()>,
{
    for _ in 0..attempts {
        if *cancelled.borrow() {
            return None;
        }
        if let Either::Left((Ok(status), _)) = select(pin!(probe()), pin!(request_timeout())).await {
            if status == "ok" {
                return (!*cancelled.borrow()).then_some(FinishPoll::Ready);
            }
        }
        if *cancelled.borrow() {
            return None;
        }
        delay().await;
    }
    (!*cancelled.borrow()).then_some(FinishPoll::TimedOut)
}

#[cfg(test)]
mod tests {
    use super::{poll_healthcheck_until_ready, FinishPoll};
    use futures::{executor::LocalPool, future::pending, task::LocalSpawnExt};
    use std::{
        cell::{Cell, RefCell},
        rc::Rc,
    };

    #[test]
    fn hung_healthcheck_request_times_out_instead_of_hanging() {
        use futures::FutureExt;

        let cancelled = Rc::new(RefCell::new(false));
        let probes = Rc::new(Cell::new(0_u32));
        let mut pool = LocalPool::new();
        let handle = pool
            .spawner()
            .spawn_local_with_handle({
                let cancelled = Rc::clone(&cancelled);
                let probes = Rc::clone(&probes);
                async move {
                    poll_healthcheck_until_ready(
                        2,
                        &cancelled,
                        move || {
                            probes.set(probes.get() + 1);
                            pending::<Result<String, ()>>()
                        },
                        || std::future::ready(()),
                        || std::future::ready(()),
                    )
                    .await
                }
            })
            .expect("spawn poll");

        pool.run_until_stalled();
        assert_eq!(probes.get(), 2, "hung probe must time out and advance all attempts");
        assert_eq!(handle.now_or_never(), Some(Some(FinishPoll::TimedOut)));
    }
}
