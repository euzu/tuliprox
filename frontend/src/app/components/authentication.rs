use crate::{
    app::{
        components::{
            login::Login, svg_icon::AppIcon, theme::Theme, LanguagePicker, LoadingScreen, ParticleFlowBackground,
            ThemePicker,
        },
        AppRoute,
    },
    error::Error,
    hooks::{use_service_context, Services},
    i18n::use_translation,
    model::EventMessage,
    services::{clear_setup_token, get_setup_token},
};
use gloo_timers::callback::Timeout;
use shared::model::permission::{source_view_permissions, Permission};
use std::future;
use yew::{prelude::*, suspense::use_future};
use yew_hooks::{use_async_with_options, UseAsyncOptions};
use yew_router::prelude::use_navigator;

/// The server authorizes each status, recording, and source-invalidation event independently.
fn should_connect_websocket(
    success: bool,
    setup_mode: bool,
    can_read_system: bool,
    can_read_recordings: bool,
    uses_source_views: bool,
) -> bool {
    success && !setup_mode && (can_read_system || can_read_recordings || uses_source_views)
}

/// Enables or disables the websocket for the current auth state.
/// Idempotent, so it can run both from the auth signal and synchronously after
/// a token refresh, before the authenticated children mount and send requests.
fn sync_websocket_connection(services: &Services, success: bool) {
    if should_connect_websocket(
        success,
        services.config.ui_config.setup_mode,
        services.auth.has_permission(Permission::SystemRead),
        services.auth.follows_recordings(),
        services.auth.has_any_permissions(source_view_permissions()),
    ) {
        services.websocket.connect_ws_with_backoff();
    } else {
        services.websocket.disconnect();
    }
}

const SESSION_EXPIRY_SKEW_SECS: i64 = 30;

fn compute_session_expiry_delay_ms(exp: i64, now_secs: i64, skew_secs: i64) -> u32 {
    let remaining_secs = exp.saturating_sub(skew_secs).saturating_sub(now_secs).max(0);
    let remaining_ms = remaining_secs.saturating_mul(1000);
    remaining_ms.min(i64::from(i32::MAX)) as u32
}

#[derive(Properties, Clone, PartialEq)]
pub struct AuthenticationProps {
    pub children: Children,
}

#[component]
pub fn Authentication(props: &AuthenticationProps) -> Html {
    let services = use_service_context();
    let loading = use_state(|| true);
    let authenticated = use_state(|| false);
    let navigator = use_navigator();
    let translate = use_translation();

    {
        let services_ctx = services.clone();
        let authenticated_state = authenticated.clone();
        let _ = use_future(|| async move {
            services_ctx
                .auth
                .auth_subscribe(&mut |success| {
                    authenticated_state.set(success);
                    sync_websocket_connection(&services_ctx, success);
                    future::ready(())
                })
                .await;
        });
    }

    {
        let services_ctx = services.clone();
        use_effect_with((), move |()| {
            let auth = services_ctx.auth.clone();
            let websocket = services_ctx.websocket.clone();
            let setup_mode = services_ctx.config.ui_config.setup_mode;
            let subid = services_ctx.event.subscribe(move |msg| {
                if msg == EventMessage::Unauthorized {
                    if setup_mode {
                        clear_setup_token();
                    }
                    // auth_subscribe reacts asynchronously; close the socket now so no further messages are processed.
                    websocket.disconnect();
                    auth.logout();
                }
            });
            move || {
                services_ctx.event.unsubscribe(subid);
                services_ctx.websocket.disconnect();
            }
        });
    }

    {
        let services_ctx = services.clone();
        let authenticated_state = authenticated.clone();
        let loading_state = loading.clone();
        use_async_with_options(
            async move {
                let setup_mode = services_ctx.config.ui_config.setup_mode;
                let result = if setup_mode && get_setup_token().is_none() {
                    Err(Error::Unauthorized)
                } else {
                    let refresh_result = services_ctx.auth.refresh().await;
                    if setup_mode && matches!(refresh_result, Err(Error::Unauthorized)) {
                        clear_setup_token();
                    }
                    refresh_result
                };
                let success = result.is_ok();
                // The auth signal fires on a later poll; enable the socket before the children mount
                // so their initial requests are queued instead of dropped.
                sync_websocket_connection(&services_ctx, success);
                authenticated_state.set(success);
                loading_state.set(false);
                result
            },
            UseAsyncOptions::enable_auto(),
        );
    }

    {
        let navigator = navigator.clone();
        use_effect_with((*loading, *authenticated), move |(loading, authenticated)| {
            if !*loading && !*authenticated {
                if let Some(navigator) = navigator.clone() {
                    navigator.replace(&AppRoute::Home);
                }
            }
            || ()
        });
    }

    {
        let services_ctx = services.clone();
        let translate = translate.clone();
        let token_exp = services.auth.token_exp_timestamp();
        use_effect_with((*authenticated, token_exp), move |(authenticated, token_exp)| {
            let mut timeout: Option<Timeout> = None;
            if *authenticated {
                if let Some(exp) = *token_exp {
                    let now_secs = js_sys::Date::now() / 1000.0;
                    let delay_ms = compute_session_expiry_delay_ms(exp, now_secs as i64, SESSION_EXPIRY_SKEW_SECS);
                    timeout = Some(Timeout::new(delay_ms, move || {
                        services_ctx.websocket.disconnect();
                        services_ctx.auth.logout();
                        services_ctx.toastr.warning(translate.t("MESSAGES.SESSION.EXPIRED"));
                    }));
                }
            }
            move || {
                drop(timeout);
            }
        });
    }

    if *loading {
        html! { <LoadingScreen/> }
    } else if *authenticated {
        html! {
            { for props.children.iter() }
        }
    } else if services.config.ui_config.setup_mode {
        html! { <SetupTokenRequired/> }
    } else {
        html! {<Login/>}
    }
}

#[component]
fn SetupTokenRequired() -> Html {
    let services = use_service_context();
    let translate = use_translation();
    let theme = use_state(Theme::get_current_theme);
    let app_title = services.config.ui_config.app_title.as_deref().unwrap_or("tuliprox");
    let app_logo = match services.config.ui_config.app_logo.as_ref() {
        Some(logo) => html! { <img src={logo.clone()} alt={format!("{app_title} logo")}/> },
        None => html! { <AppIcon name="Logo" width={"48"} height={"48"}/> },
    };
    let handle_theme_select = {
        let theme = theme.clone();
        Callback::from(move |new_theme: Theme| {
            if new_theme != *theme {
                new_theme.switch_theme();
                theme.set(new_theme);
            }
        })
    };

    html! {
        <>
            <ParticleFlowBackground />
            <div class="tp__login-view">
                <div class="tp__login-view__toolbar">
                    <LanguagePicker />
                    <ThemePicker theme={*theme} on_select={handle_theme_select} />
                </div>
                <div class="tp__login-view__header">
                    <div class="tp__login-view__header-logo">{app_logo}</div>
                    <div class="tp__login-view__header-title">{app_title.to_string()}</div>
                </div>
                <div role="alert" class="tp__login-view__message tp__error-text">
                    {translate.t("SETUP.MSG.TOKEN_MISSING_OR_INVALID")}
                </div>
            </div>
        </>
    }
}

#[cfg(test)]
mod tests {
    use super::{compute_session_expiry_delay_ms, should_connect_websocket, SESSION_EXPIRY_SKEW_SECS};

    #[test]
    fn websocket_connects_for_authenticated_consumers_of_live_data() {
        assert!(should_connect_websocket(true, false, true, false, false));
        assert!(should_connect_websocket(true, false, false, true, false), "a recording-only user needs the snapshot");
        assert!(should_connect_websocket(true, false, false, false, true));
        assert!(!should_connect_websocket(false, false, true, true, true));
        assert!(!should_connect_websocket(true, true, true, true, true));
        assert!(!should_connect_websocket(true, false, false, false, false));
    }

    #[test]
    fn session_expiry_delay_clamps_large_token_ttls_to_browser_safe_max() {
        let now_secs = 1_700_000_000;
        let hundred_years_secs = 100_i64 * 365 * 24 * 60 * 60;
        let exp = now_secs + hundred_years_secs;

        assert_eq!(compute_session_expiry_delay_ms(exp, now_secs, SESSION_EXPIRY_SKEW_SECS), i32::MAX as u32);
    }
}
