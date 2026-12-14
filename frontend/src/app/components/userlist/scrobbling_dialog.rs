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

/// Stores the popup that waits for its hand-off and returns the
/// popup it replaces, so the caller closes the replaced one.
fn replace_pending<T>(pending: &mut Option<(u64, T)>, token: u64, value: Option<T>) -> Option<T> {
    let next = value.map(|window| (token, window));
    std::mem::replace(pending, next).map(|(_, window)| window)
}

/// Takes the pending popup only when it belongs to `token`. A stale
/// completion must never touch the popup of a newer request.
fn take_pending_for_token<T>(pending: &mut Option<(u64, T)>, token: u64) -> Option<T> {
    if pending.as_ref().is_some_and(|(stored, _)| *stored == token) {
        pending.take().map(|(_, window)| window)
    } else {
        None
    }
}

fn close_popup(popup: &Option<web_sys::Window>) {
    if let Some(window) = popup {
        let _ = window.close();
    }
}

/// Takes and closes the popup that still waits for its hand-off to
/// Last.fm. A popup already handed off is no longer pending, so the
/// unmount cleanup leaves it open.
fn close_pending_popup(pending: &mut Option<(u64, web_sys::Window)>) -> bool {
    match pending.take() {
        Some((_, window)) => {
            let _ = window.close();
            true
        }
        None => false,
    }
}

/// Drops the opener link before the popup navigates to Last.fm, so
/// the external page cannot reach this admin tab.
fn clear_opener(window: &web_sys::Window) {
    let _ = js_sys::Reflect::set(window, &"opener".into(), &wasm_bindgen::JsValue::NULL);
}

fn show_load_retry(has_status: bool, loading: bool) -> bool { !has_status && !loading }

/// The input clears after a successful save only when it still holds the
/// submitted value; text typed during the request stays untouched.
fn should_clear_token_input(current: &str, submitted: &str) -> bool { current.trim() == submitted }

/// Clears `latest` in place when it still holds the submitted value
/// and reports whether the rendered input must clear with it.
fn clear_token_if_unchanged(latest: &mut String, submitted: &str) -> bool {
    if should_clear_token_input(latest, submitted) {
        latest.clear();
        true
    } else {
        false
    }
}

#[component]
pub fn ScrobblingDialog(props: &ScrobblingDialogProps) -> Html {
    let translate = use_translation();
    let services = use_service_context();
    let status = use_state(|| None::<ScrobblingStatusDto>);
    let loading = use_state(|| true);
    let token_input = use_state(String::new);
    let busy = use_state(|| false);
    let request_seq = use_mut_ref(|| 0u64);
    let pending_popup = use_mut_ref(|| None::<(u64, web_sys::Window)>);
    // The state handle holds the value of its render, so the latest
    // typed token lives in this mirror for the async completions.
    let latest_token_input = use_mut_ref(String::new);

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
        let latest_token_input = latest_token_input.clone();
        let busy = busy.clone();
        let request_seq = request_seq.clone();
        let translate = translate.clone();
        let username = props.username.clone();
        Callback::from(move |_: String| {
            let token = latest_token_input.borrow().trim().to_string();
            if token.is_empty() {
                services.toastr.error(translate.t("MESSAGES.SCROBBLING_TOKEN_REQUIRED"));
                return;
            }
            let services = services.clone();
            let status = status.clone();
            let token_input = token_input.clone();
            let latest_token_input = latest_token_input.clone();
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
                            if clear_token_if_unchanged(&mut latest_token_input.borrow_mut(), &submitted) {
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
        let latest_token_input = latest_token_input.clone();
        let busy = busy.clone();
        let request_seq = request_seq.clone();
        let translate = translate.clone();
        let username = props.username.clone();
        Callback::from(move |_: String| {
            let submitted = latest_token_input.borrow().trim().to_string();
            let services = services.clone();
            let status = status.clone();
            let token_input = token_input.clone();
            let latest_token_input = latest_token_input.clone();
            let busy = busy.clone();
            let request_seq = request_seq.clone();
            let translate = translate.clone();
            let username = username.clone();
            let request_token = next_request_token(&mut request_seq.borrow_mut());
            busy.set(true);
            spawn_local(async move {
                let outcome = services.user.put_listenbrainz_token(&username, None).await;
                if is_latest_request(*request_seq.borrow(), request_token) {
                    match outcome {
                        Ok(Some(value)) => {
                            status.set(Some(value));
                            if clear_token_if_unchanged(&mut latest_token_input.borrow_mut(), &submitted) {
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
            let request_token = next_request_token(&mut request_seq.borrow_mut());
            // Open the blank window inside the click gesture. Browsers
            // block a popup that opens after an awaited request ends.
            let popup =
                web_sys::window().and_then(|window| window.open_with_url_and_target("", "_blank").ok().flatten());
            if let Some(replaced) = replace_pending(&mut pending_popup.borrow_mut(), request_token, popup.clone()) {
                let _ = replaced.close();
            }
            let services = services.clone();
            let busy = busy.clone();
            let request_seq = request_seq.clone();
            let pending_popup = pending_popup.clone();
            let translate = translate.clone();
            let username = username.clone();
            busy.set(true);
            spawn_local(async move {
                let outcome = services.user.connect_lastfm(&username).await;
                if !is_latest_request(*request_seq.borrow(), request_token) {
                    // Close only this request's popup; a newer request
                    // owns the pending entry and its popup.
                    let _ = take_pending_for_token(&mut pending_popup.borrow_mut(), request_token);
                    close_popup(&popup);
                    return;
                }
                match outcome {
                    Ok(Some(value)) => match &popup {
                        Some(window) if !window.closed().unwrap_or(true) => {
                            // Hand-off done: the unmount cleanup must
                            // leave this popup open.
                            let _ = take_pending_for_token(&mut pending_popup.borrow_mut(), request_token);
                            clear_opener(window);
                            let _ = window.location().set_href(&value.auth_url);
                        }
                        _ => {
                            let _ = take_pending_for_token(&mut pending_popup.borrow_mut(), request_token);
                            services.toastr.error(format!(
                                "{}: {}",
                                translate.t("MESSAGES.SCROBBLING_CONNECT_FAILED"),
                                value.auth_url
                            ));
                        }
                    },
                    Ok(None) => {
                        let _ = take_pending_for_token(&mut pending_popup.borrow_mut(), request_token);
                        close_popup(&popup);
                    }
                    Err(err) => {
                        let _ = take_pending_for_token(&mut pending_popup.borrow_mut(), request_token);
                        close_popup(&popup);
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
        let latest_token_input = latest_token_input.clone();
        Callback::from(move |value: String| {
            *latest_token_input.borrow_mut() = value.clone();
            token_input.set(value);
        })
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
        clear_token_if_unchanged, close_pending_popup, invalidate_pending_requests, is_latest_request,
        next_request_token, replace_pending, should_clear_token_input, show_load_retry, take_pending_for_token,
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
        let mut pending: Option<(u64, web_sys::Window)> = None;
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

    #[test]
    fn replacing_pending_popup_returns_the_replaced_popup() {
        let mut pending: Option<(u64, &str)> = None;
        assert_eq!(replace_pending(&mut pending, 1, Some("popup1")), None);
        assert_eq!(pending, Some((1, "popup1")));
        assert_eq!(replace_pending(&mut pending, 2, Some("popup2")), Some("popup1"));
        assert_eq!(pending, Some((2, "popup2")));
        assert_eq!(replace_pending(&mut pending, 3, None), Some("popup2"));
        assert_eq!(pending, None);
    }

    #[test]
    fn stale_connect_completion_keeps_the_newer_pending_popup() {
        let mut pending: Option<(u64, &str)> = None;
        let mut current = 0u64;
        let first_token = next_request_token(&mut current);
        assert_eq!(replace_pending(&mut pending, first_token, Some("popup1")), None);
        let second_token = next_request_token(&mut current);
        assert_eq!(replace_pending(&mut pending, second_token, Some("popup2")), Some("popup1"));
        assert!(!is_latest_request(current, first_token));
        assert_eq!(take_pending_for_token(&mut pending, first_token), None);
        assert_eq!(pending, Some((2, "popup2")));
        assert!(is_latest_request(current, second_token));
        assert_eq!(take_pending_for_token(&mut pending, second_token), Some("popup2"));
        assert_eq!(pending, None);
    }

    #[test]
    fn token_mirror_edited_during_request_stays_untouched() {
        let mut latest = "token-b".to_string();
        assert!(!clear_token_if_unchanged(&mut latest, "token-a"));
        assert_eq!(latest, "token-b");
        let mut latest = "  token-a  ".to_string();
        assert!(clear_token_if_unchanged(&mut latest, "token-a"));
        assert_eq!(latest, "");
    }
}
