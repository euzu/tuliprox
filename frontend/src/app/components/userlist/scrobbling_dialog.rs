use crate::{
    app::components::{input::Input, CustomDialog, TextButton},
    config_field_child,
    hooks::use_service_context,
    i18n::use_translation,
    services::ScrobblingStatusDto,
};
use log::error;
use yew::{platform::spawn_local, prelude::*};

#[derive(Properties, PartialEq, Clone)]
pub struct ScrobblingDialogProps {
    pub username: String,
    pub on_close: Callback<()>,
}

fn next_request_token(current: &mut u64) -> u64 {
    *current += 1;
    *current
}

fn is_latest_request(current: u64, token: u64) -> bool { current == token }

/// Bumps the sequence so every in-flight request turns stale. The
/// unmount cleanup uses it, so a late response cannot touch the dialog
/// or navigate a popup after the dialog is gone.
fn invalidate_pending_requests(current: &mut u64) -> u64 { next_request_token(current) }

/// Takes and closes the popup that still waits for its hand-off to
/// Last.fm. A popup already handed off is no longer pending, so the
/// unmount cleanup leaves it open.
fn close_pending_popup(pending: &mut Option<web_sys::Window>) -> bool {
    match pending.take() {
        Some(window) => {
            let _ = window.close();
            true
        }
        None => false,
    }
}

fn show_load_retry(has_status: bool, loading: bool) -> bool { !has_status && !loading }

/// The input clears after a successful save only when it still holds the
/// submitted value; text typed during the request stays untouched.
fn should_clear_token_input(current: &str, submitted: &str) -> bool { current.trim() == submitted }

#[component]
pub fn ScrobblingDialog(props: &ScrobblingDialogProps) -> Html {
    let translate = use_translation();
    let services = use_service_context();
    let status = use_state(|| None::<ScrobblingStatusDto>);
    let loading = use_state(|| true);
    let token_input = use_state(String::new);
    let busy = use_state(|| false);
    let request_seq = use_mut_ref(|| 0u64);
    let pending_popup = use_mut_ref(|| None::<web_sys::Window>);

    let load_status = {
        let services = services.clone();
        let status = status.clone();
        let loading = loading.clone();
        let request_seq = request_seq.clone();
        let translate = translate.clone();
        let username = props.username.clone();
        Callback::from(move |()| {
            let services = services.clone();
            let status = status.clone();
            let loading = loading.clone();
            let request_seq = request_seq.clone();
            let translate = translate.clone();
            let username = username.clone();
            let request_token = next_request_token(&mut request_seq.borrow_mut());
            loading.set(true);
            spawn_local(async move {
                let outcome = services.user.get_scrobbling(&username).await;
                if is_latest_request(*request_seq.borrow(), request_token) {
                    match outcome {
                        Ok(Some(value)) => status.set(Some(value)),
                        Ok(None) => {}
                        Err(err) => {
                            error!("Loading scrobbling status failed: {err}");
                            services.toastr.error(translate.t("MESSAGES.SCROBBLING_LOAD_FAILED"));
                        }
                    }
                    loading.set(false);
                }
            });
        })
    };

    {
        let load_status = load_status.clone();
        let request_seq = request_seq.clone();
        let pending_popup = pending_popup.clone();
        use_effect_with(props.username.clone(), move |_| {
            load_status.emit(());
            let request_seq = request_seq.clone();
            let pending_popup = pending_popup.clone();
            move || {
                invalidate_pending_requests(&mut request_seq.borrow_mut());
                close_pending_popup(&mut pending_popup.borrow_mut());
            }
        });
    }

    let handle_refresh = {
        let load_status = load_status.clone();
        Callback::from(move |_: String| load_status.emit(()))
    };

    let handle_retry = {
        let load_status = load_status.clone();
        Callback::from(move |_: String| load_status.emit(()))
    };

    let handle_save_token = {
        let services = services.clone();
        let status = status.clone();
        let token_input = token_input.clone();
        let busy = busy.clone();
        let request_seq = request_seq.clone();
        let translate = translate.clone();
        let username = props.username.clone();
        Callback::from(move |_: String| {
            let token = (*token_input).trim().to_string();
            if token.is_empty() {
                services.toastr.error(translate.t("MESSAGES.SCROBBLING_TOKEN_REQUIRED"));
                return;
            }
            let services = services.clone();
            let status = status.clone();
            let token_input = token_input.clone();
            let busy = busy.clone();
            let request_seq = request_seq.clone();
            let translate = translate.clone();
            let username = username.clone();
            let request_token = next_request_token(&mut request_seq.borrow_mut());
            busy.set(true);
            spawn_local(async move {
                let submitted = token.clone();
                let outcome = services.user.put_listenbrainz_token(&username, Some(token)).await;
                if is_latest_request(*request_seq.borrow(), request_token) {
                    match outcome {
                        Ok(Some(value)) => {
                            status.set(Some(value));
                            if should_clear_token_input(&token_input, &submitted) {
                                token_input.set(String::new());
                            }
                            services.toastr.success(translate.t("MESSAGES.SCROBBLING_SAVED"));
                        }
                        Ok(None) => {}
                        Err(err) => {
                            error!("Saving the ListenBrainz token failed: {err}");
                            services.toastr.error(translate.t("MESSAGES.SCROBBLING_SAVE_FAILED"));
                        }
                    }
                    busy.set(false);
                }
            });
        })
    };

    let handle_clear_token = {
        let services = services.clone();
        let status = status.clone();
        let token_input = token_input.clone();
        let busy = busy.clone();
        let request_seq = request_seq.clone();
        let translate = translate.clone();
        let username = props.username.clone();
        Callback::from(move |_: String| {
            let services = services.clone();
            let status = status.clone();
            let token_input = token_input.clone();
            let busy = busy.clone();
            let request_seq = request_seq.clone();
            let translate = translate.clone();
            let username = username.clone();
            let request_token = next_request_token(&mut request_seq.borrow_mut());
            busy.set(true);
            spawn_local(async move {
                let submitted = (*token_input).trim().to_string();
                let outcome = services.user.put_listenbrainz_token(&username, None).await;
                if is_latest_request(*request_seq.borrow(), request_token) {
                    match outcome {
                        Ok(Some(value)) => {
                            status.set(Some(value));
                            if should_clear_token_input(&token_input, &submitted) {
                                token_input.set(String::new());
                            }
                            services.toastr.success(translate.t("MESSAGES.SCROBBLING_CLEARED"));
                        }
                        Ok(None) => {}
                        Err(err) => {
                            error!("Clearing the ListenBrainz token failed: {err}");
                            services.toastr.error(translate.t("MESSAGES.SCROBBLING_SAVE_FAILED"));
                        }
                    }
                    busy.set(false);
                }
            });
        })
    };

    let handle_connect_lastfm = {
        let services = services.clone();
        let busy = busy.clone();
        let request_seq = request_seq.clone();
        let pending_popup = pending_popup.clone();
        let translate = translate.clone();
        let username = props.username.clone();
        Callback::from(move |_: String| {
            // Open the blank window inside the click gesture. Browsers
            // block a popup that opens after an awaited request ends.
            let popup =
                web_sys::window().and_then(|window| window.open_with_url_and_target("", "_blank").ok().flatten());
            *pending_popup.borrow_mut() = popup.clone();
            let services = services.clone();
            let busy = busy.clone();
            let request_seq = request_seq.clone();
            let pending_popup = pending_popup.clone();
            let translate = translate.clone();
            let username = username.clone();
            let request_token = next_request_token(&mut request_seq.borrow_mut());
            busy.set(true);
            spawn_local(async move {
                let outcome = services.user.connect_lastfm(&username).await;
                if !is_latest_request(*request_seq.borrow(), request_token) {
                    close_pending_popup(&mut pending_popup.borrow_mut());
                    return;
                }
                match outcome {
                    Ok(Some(value)) => match &popup {
                        Some(window) if !window.closed().unwrap_or(true) => {
                            // Hand-off done: the unmount cleanup must
                            // leave this popup open.
                            *pending_popup.borrow_mut() = None;
                            let _ = window.location().set_href(&value.auth_url);
                        }
                        _ => {
                            let _ = pending_popup.borrow_mut().take();
                            services.toastr.error(format!(
                                "{}: {}",
                                translate.t("MESSAGES.SCROBBLING_CONNECT_FAILED"),
                                value.auth_url
                            ));
                        }
                    },
                    Ok(None) => {
                        close_pending_popup(&mut pending_popup.borrow_mut());
                    }
                    Err(err) => {
                        close_pending_popup(&mut pending_popup.borrow_mut());
                        error!("Starting the Last.fm connection failed: {err}");
                        services.toastr.error(translate.t("MESSAGES.SCROBBLING_CONNECT_FAILED"));
                    }
                }
                busy.set(false);
            });
        })
    };

    let handle_disconnect_lastfm = {
        let services = services.clone();
        let status = status.clone();
        let busy = busy.clone();
        let request_seq = request_seq.clone();
        let translate = translate.clone();
        let username = props.username.clone();
        Callback::from(move |_: String| {
            let services = services.clone();
            let status = status.clone();
            let busy = busy.clone();
            let request_seq = request_seq.clone();
            let translate = translate.clone();
            let username = username.clone();
            let request_token = next_request_token(&mut request_seq.borrow_mut());
            busy.set(true);
            spawn_local(async move {
                let outcome = services.user.disconnect_lastfm(&username).await;
                if is_latest_request(*request_seq.borrow(), request_token) {
                    match outcome {
                        Ok(Some(value)) => {
                            status.set(Some(value));
                            services.toastr.success(translate.t("MESSAGES.SCROBBLING_DISCONNECTED"));
                        }
                        Ok(None) => {}
                        Err(err) => {
                            error!("Disconnecting Last.fm failed: {err}");
                            services.toastr.error(translate.t("MESSAGES.SCROBBLING_DISCONNECT_FAILED"));
                        }
                    }
                    busy.set(false);
                }
            });
        })
    };

    let handle_close = {
        let on_close = props.on_close.clone();
        Callback::from(move |_: String| on_close.emit(()))
    };
    let handle_dialog_close = {
        let on_close = props.on_close.clone();
        Callback::from(move |()| on_close.emit(()))
    };

    let token_on_change = {
        let token_input = token_input.clone();
        Callback::from(move |value: String| token_input.set(value))
    };

    let is_busy = *busy;
    let retry_visible = show_load_retry(status.is_some(), *loading);
    let body = match status.as_ref() {
        Some(value) => {
            let listenbrainz_configured = value.listenbrainz.configured;
            let lastfm_connected = value.lastfm.connected;
            let clear_listenbrainz_button = html! {
                <TextButton
                    class="secondary"
                    name="clear_listenbrainz_token"
                    icon="Clear"
                    title={translate.t("LABEL.CLEAR")}
                    disabled={is_busy || !listenbrainz_configured}
                    onclick={handle_clear_token.clone()}
                />
            };
            let disconnect_lastfm_button = html! {
                <TextButton
                    class="secondary"
                    name="disconnect_lastfm"
                    icon="Disconnect"
                    title={translate.t("LABEL.DISCONNECT_LASTFM")}
                    disabled={is_busy}
                    onclick={handle_disconnect_lastfm.clone()}
                />
            };
            html! {
                <>
                    <div class="tp__scrobbling-dialog__section">
                        <h3>{ translate.t("LABEL.LISTENBRAINZ") }</h3>
                        { config_field_child!(translate.t("LABEL.STATUS"), "SCROBBLING.LISTENBRAINZ_STATUS", {
                            let text = translate.t(if listenbrainz_configured { "LABEL.CONFIGURED" } else { "LABEL.NOT_CONFIGURED" });
                            html! { <span class="tp__form-field__value">{text}</span> }
                        }) }
                        {
                            if value.services.listenbrainz_enabled {
                                html! {
                                    <>
                                        <Input
                                            label={Some(translate.t("LABEL.LISTENBRAINZ_TOKEN"))}
                                            name="listenbrainz_token"
                                            field_id={Some("SCROBBLING.LISTENBRAINZ_TOKEN".to_string())}
                                            hidden={true}
                                            disabled={is_busy}
                                            value={(*token_input).clone()}
                                            on_change={Some(token_on_change.clone())}
                                        />
                                        <div class="tp__scrobbling-dialog__actions">
                                            {
                                                if listenbrainz_configured {
                                                    clear_listenbrainz_button.clone()
                                                } else {
                                                    html! {}
                                                }
                                            }
                                            <TextButton
                                                class="primary"
                                                name="save_listenbrainz_token"
                                                icon="Save"
                                                title={translate.t("LABEL.SAVE")}
                                                disabled={is_busy}
                                                onclick={handle_save_token.clone()}
                                            />
                                        </div>
                                    </>
                                }
                            } else if listenbrainz_configured {
                                html! {
                                    <>
                                        <div class="tp__scrobbling-dialog__actions">
                                            { clear_listenbrainz_button.clone() }
                                        </div>
                                        <p class="tp__scrobbling-dialog__note">{ translate.t("INFO.LISTENBRAINZ_DISABLED") }</p>
                                    </>
                                }
                            } else {
                                html! { <p class="tp__scrobbling-dialog__note">{ translate.t("INFO.LISTENBRAINZ_DISABLED") }</p> }
                            }
                        }
                    </div>
                    <div class="tp__scrobbling-dialog__section">
                        <h3>{ translate.t("LABEL.LASTFM") }</h3>
                        { config_field_child!(translate.t("LABEL.STATUS"), "SCROBBLING.LASTFM_STATUS", {
                            let text = translate.t(if lastfm_connected { "LABEL.CONNECTED" } else { "LABEL.NOT_CONNECTED" });
                            html! { <span class="tp__form-field__value">{text}</span> }
                        }) }
                        {
                            if let Some(lastfm_username) = value.lastfm.username.as_ref() {
                                config_field_child!(translate.t("LABEL.LASTFM_USERNAME"), "SCROBBLING.LASTFM_USERNAME", {
                                    html! { <span class="tp__form-field__value">{ lastfm_username.clone() }</span> }
                                })
                            } else {
                                html! {}
                            }
                        }
                        {
                            if value.services.lastfm_enabled {
                                html! {
                                    <>
                                        <div class="tp__scrobbling-dialog__actions">
                                            <TextButton
                                                class="secondary"
                                                name="refresh_scrobbling"
                                                icon="Refresh"
                                                title={translate.t("LABEL.REFRESH")}
                                                disabled={is_busy}
                                                onclick={handle_refresh.clone()}
                                            />
                                            {
                                                if lastfm_connected {
                                                    disconnect_lastfm_button.clone()
                                                } else {
                                                    html! {
                                                        <TextButton
                                                            class="primary"
                                                            name="connect_lastfm"
                                                            icon="Link"
                                                            title={translate.t("LABEL.CONNECT_LASTFM")}
                                                            disabled={is_busy}
                                                            onclick={handle_connect_lastfm.clone()}
                                                        />
                                                    }
                                                }
                                            }
                                        </div>
                                        <p class="tp__scrobbling-dialog__note">{ translate.t("INFO.SCROBBLING_CONNECT_HINT") }</p>
                                    </>
                                }
                            } else if lastfm_connected {
                                html! {
                                    <>
                                        <div class="tp__scrobbling-dialog__actions">
                                            { disconnect_lastfm_button.clone() }
                                        </div>
                                        <p class="tp__scrobbling-dialog__note">{ translate.t("INFO.LASTFM_DISABLED") }</p>
                                    </>
                                }
                            } else {
                                html! { <p class="tp__scrobbling-dialog__note">{ translate.t("INFO.LASTFM_DISABLED") }</p> }
                            }
                        }
                    </div>
                </>
            }
        }
        None => {
            if *loading {
                html! { <p class="tp__scrobbling-dialog__note">{ translate.t("LABEL.LOADING") }</p> }
            } else if retry_visible {
                html! {
                    <div class="tp__scrobbling-dialog__actions">
                        <p class="tp__scrobbling-dialog__note">{ translate.t("MESSAGES.SCROBBLING_LOAD_FAILED") }</p>
                        <TextButton
                            class="primary"
                            name="retry_scrobbling_load"
                            icon="Refresh"
                            title={translate.t("LABEL.RETRY")}
                            disabled={is_busy}
                            onclick={handle_retry.clone()}
                        />
                    </div>
                }
            } else {
                html! { <p class="tp__scrobbling-dialog__note">{ translate.t("MESSAGES.SCROBBLING_LOAD_FAILED") }</p> }
            }
        }
    };

    html! {
        <CustomDialog
            open={true}
            class={Some("tp__scrobbling-dialog".to_string())}
            modal={true}
            close_on_backdrop_click={false}
            on_close={Some(handle_dialog_close)}
        >
            <h2>{ translate.t("LABEL.MUSIC_SCROBBLING") }</h2>
            <div class="tp__scrobbling-dialog__body">
                { body }
            </div>
            <div class="tp__dialog__toolbar">
                <TextButton
                    class="secondary"
                    name="close_scrobbling_dialog"
                    icon="Close"
                    title={translate.t("LABEL.CLOSE")}
                    onclick={handle_close}
                />
            </div>
        </CustomDialog>
    }
}

#[cfg(test)]
mod tests {
    use super::{
        close_pending_popup, invalidate_pending_requests, is_latest_request, next_request_token,
        should_clear_token_input, show_load_retry,
    };

    #[test]
    fn stale_refresh_response_is_not_latest_after_save() {
        let mut current = 0u64;
        let refresh_token = next_request_token(&mut current);
        let save_token = next_request_token(&mut current);
        assert_eq!((refresh_token, save_token), (1, 2));
        assert!(!is_latest_request(current, refresh_token));
        assert!(is_latest_request(current, save_token));
    }

    #[test]
    fn token_input_clears_only_when_unchanged_since_submit() {
        assert!(should_clear_token_input("token-a", "token-a"));
        assert!(should_clear_token_input("  token-a  ", "token-a"));
        assert!(!should_clear_token_input("token-b", "token-a"));
        assert!(!should_clear_token_input("", "token-a"));
    }

    #[test]
    fn unmount_invalidation_makes_pending_request_stale() {
        let mut current = 0u64;
        let pending_token = next_request_token(&mut current);
        assert!(is_latest_request(current, pending_token));
        let after_unmount = invalidate_pending_requests(&mut current);
        assert_eq!(after_unmount, 2);
        assert!(!is_latest_request(current, pending_token));
    }

    #[test]
    fn unmount_closes_no_popup_when_none_is_pending() {
        let mut pending: Option<web_sys::Window> = None;
        assert!(!close_pending_popup(&mut pending));
        assert!(pending.is_none());
    }

    #[test]
    fn retry_shows_only_in_idle_failure_view() {
        assert!(show_load_retry(false, false));
        assert!(!show_load_retry(true, false));
        assert!(!show_load_retry(false, true));
        assert!(!show_load_retry(true, true));
    }
}
