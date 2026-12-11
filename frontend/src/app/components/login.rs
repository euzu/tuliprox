use crate::{
    app::components::{
        input::Input, svg_icon::AppIcon, theme::Theme, LanguagePicker, ParticleFlowBackground, TextButton, ThemePicker,
    },
    error::Error,
    hooks::use_service_context,
    i18n::use_translation,
};
use shared::model::SignInDenyReason;
use std::str::FromStr;
use web_sys::HtmlInputElement;
use yew::prelude::*;
use yew_hooks::use_async;

/// The message for a failed sign-in: the account state when the server named it, otherwise the generic text.
fn sign_in_error_key(err: &Error) -> &'static str {
    let Error::Forbidden(reason) = err else {
        return "MESSAGES.LOGIN.FAILED";
    };
    match SignInDenyReason::from_str(reason) {
        Ok(SignInDenyReason::AccountExpired) => "MESSAGES.LOGIN.ACCOUNT_EXPIRED",
        Ok(SignInDenyReason::AccountDisabled) => "MESSAGES.LOGIN.ACCOUNT_DISABLED",
        Ok(SignInDenyReason::AccountBanned) => "MESSAGES.LOGIN.ACCOUNT_BANNED",
        Ok(SignInDenyReason::AccountInactive) => "MESSAGES.LOGIN.ACCOUNT_INACTIVE",
        Ok(SignInDenyReason::AccountUnavailable) => "MESSAGES.LOGIN.ACCOUNT_UNAVAILABLE",
        Err(_) => "MESSAGES.LOGIN.FAILED",
    }
}

#[component]
pub fn Login() -> Html {
    let services = use_service_context();
    let username_ref = use_node_ref();
    let password_ref = use_node_ref();
    let auth_error = use_state(|| None::<&'static str>);
    let translation = use_translation();
    let theme = use_state(Theme::get_current_theme);
    let clear_auth_error = {
        let auth_error = auth_error.clone();
        Callback::from(move |_: String| auth_error.set(None))
    };

    let app_title = services.config.ui_config.app_title.as_ref().map_or("tuliprox", |v| v.as_str());

    let services_ctx = services.clone();
    let app_logo = use_memo(services_ctx, |service| {
        let alt = format!("{} logo", service.config.ui_config.app_title.as_deref().unwrap_or("tuliprox"));
        match service.config.ui_config.app_logo.as_ref() {
            Some(logo) => html! { <img src={logo.clone()} alt={alt}/> },
            None => html! { <AppIcon name="Logo"  width={"48"} height={"48"}/> },
        }
    });

    let authenticate = {
        let services_ctx = services.clone();
        let auth_error = auth_error.clone();
        let u_ref = username_ref.clone();
        let p_ref = password_ref.clone();
        use_async(async move {
            let username = u_ref.cast::<HtmlInputElement>().map(|input| input.value()).unwrap_or_default();
            let password = p_ref.cast::<HtmlInputElement>().map(|input| input.value()).unwrap_or_default();
            let result = services_ctx.auth.authenticate(username, password).await;
            auth_error.set(result.as_ref().err().map(sign_in_error_key));
            result
        })
    };

    let handle_login = {
        let authenticator = authenticate.clone();
        let username_ref = username_ref.clone();
        let password_ref = password_ref.clone();
        Callback::from(move |_: String| {
            if !authenticator.loading {
                let fields_valid = username_ref.cast::<HtmlInputElement>().is_some_and(|input| input.report_validity())
                    && password_ref.cast::<HtmlInputElement>().is_some_and(|input| input.report_validity());
                if fields_valid {
                    authenticator.run();
                }
            }
        })
    };

    let handle_key_down = {
        let handle_login = handle_login.clone();
        Callback::from(move |e: KeyboardEvent| {
            if e.key() == "Enter" {
                e.prevent_default();
                e.stop_propagation();
                handle_login.emit(String::new());
            }
        })
    };

    let handle_theme_select = {
        let theme = theme.clone();
        Callback::from(move |new_theme: Theme| {
            if new_theme == *theme {
                return;
            }
            new_theme.switch_theme();
            theme.set(new_theme);
        })
    };

    {
        let input_ref = username_ref.clone();
        // Focus the username field once on mount only. Running this on every render
        // stole focus back to username whenever the component re-rendered (e.g. on the
        // first keystroke in the password field).
        use_effect_with((), move |()| {
            if let Some(input) = input_ref.cast::<HtmlInputElement>() {
                let _ = input.focus();
            }
        });
    }

    html! {
        <>
        <ParticleFlowBackground />
        <div class="tp__login-view">
           <div class="tp__login-view__toolbar">
                <LanguagePicker />
                <ThemePicker theme={*theme} on_select={handle_theme_select} />
           </div>
           <div class={"tp__login-view__header"}>
                <div class={"tp__login-view__header-logo"}>{app_logo.as_ref().clone()}</div>
                <div class={"tp__login-view__header-title"}>{ app_title.to_string() }</div>
            </div>
            <div class="tp__login-view__message">{translation.t("MESSAGES.LOGIN.MESSAGE")}</div>
            <form>
                <div class="tp__login-view__form">
                    <div class="tp__login-view__field">
                        <label class="tp__login-view__field-label" for="username">{translation.t("LABEL.USERNAME")}</label>
                        <Input aria_label={translation.t("LABEL.USERNAME")} input_ref={username_ref} name="username" required=true autocomplete={true} on_change={clear_auth_error.clone()} onkeydown={handle_key_down.clone()} icon="User"/>
                    </div>
                    <div class="tp__login-view__field">
                        <label class="tp__login-view__field-label" for="password">{translation.t("LABEL.PASSWORD")}</label>
                        <Input aria_label={translation.t("LABEL.PASSWORD")} input_ref={password_ref} name="password" hidden={true} required=true autocomplete={true} on_change={clear_auth_error} onkeydown={handle_key_down} icon="Lock"/>
                    </div>
                    <div class="tp__login-view__form-action">
                        <TextButton class="primary" name="login" disabled={authenticate.loading} title={ translation.t("LABEL.LOGIN")} onclick={handle_login}></TextButton>
                        <span role="alert" class={if auth_error.is_some() { "tp__error-text" } else { "tp__hidden" }}>{ auth_error.map(|key| translation.t(key)).unwrap_or_default() }</span>
                    </div>
                </div>
            </form>
        </div>
        </>
    }
}

#[cfg(test)]
mod tests {
    use super::sign_in_error_key;
    use crate::error::Error;

    #[test]
    fn sign_in_error_names_the_account_state() {
        let forbidden = |reason: &str| Error::Forbidden(reason.to_string());
        assert_eq!(sign_in_error_key(&forbidden("account_expired")), "MESSAGES.LOGIN.ACCOUNT_EXPIRED");
        assert_eq!(sign_in_error_key(&forbidden("account_disabled")), "MESSAGES.LOGIN.ACCOUNT_DISABLED");
        assert_eq!(sign_in_error_key(&forbidden("account_banned")), "MESSAGES.LOGIN.ACCOUNT_BANNED");
        assert_eq!(sign_in_error_key(&forbidden("account_inactive")), "MESSAGES.LOGIN.ACCOUNT_INACTIVE");
        assert_eq!(sign_in_error_key(&forbidden("account_unavailable")), "MESSAGES.LOGIN.ACCOUNT_UNAVAILABLE");
        assert_eq!(sign_in_error_key(&forbidden("Forbidden")), "MESSAGES.LOGIN.FAILED");
        assert_eq!(sign_in_error_key(&Error::Unauthorized), "MESSAGES.LOGIN.FAILED");
    }
}
