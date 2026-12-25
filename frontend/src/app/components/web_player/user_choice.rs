use crate::{
    app::components::{
        loading_indicator::LoadingIndicator, DropDownOption, DropDownSelection, PageHeader, Select, TextButton,
    },
    hooks::{has_unsaved_changes, use_service_context},
    i18n::use_translation,
    services::{play_as_user, WebPlayerService},
    utils::{get_local_storage_item, set_local_storage_item},
};
use shared::model::WebPlayerUserDto;
use std::rc::Rc;
use yew::{component, html, platform::spawn_local, use_effect_with, use_memo, use_state, Callback, Html};

/// The user the player was opened as last, on this device.
const LAST_USER_KEY: &str = "tp-web-player-user";

/// The user to start with: the last one if the player can still be opened as them, or the only one there is.
fn preselected(users: &[WebPlayerUserDto], last: Option<&str>) -> Option<String> {
    let last = users.iter().find(|user| Some(user.username.as_str()) == last);
    let only = || users.first().filter(|_| users.len() == 1);
    last.or_else(only).map(|user| user.username.clone())
}

/// Where an administrator picks the user the web player is opened as.
#[component]
pub fn WebPlayerUserChoice() -> Html {
    let services = use_service_context();
    let translate = use_translation();
    let users = use_state(|| None::<Result<Vec<WebPlayerUserDto>, ()>>);
    let chosen = use_state(|| None::<String>);
    let opening = use_state(|| false);

    {
        let (users, chosen) = (users.setter(), chosen.setter());
        use_effect_with((), move |()| {
            spawn_local(async move {
                let found = WebPlayerService::new().users().await.map_err(|_| ());
                if let Ok(found) = &found {
                    chosen.set(preselected(found, get_local_storage_item(LAST_USER_KEY).as_deref()));
                }
                users.set(Some(found));
            });
        });
    }

    let options = use_memo(((*users).clone(), (*chosen).clone()), |(users, chosen)| {
        let users = users.as_ref().and_then(|users| users.as_deref().ok()).unwrap_or_default();
        users
            .iter()
            .map(|user| {
                let label = html! { format!("{} ({})", user.username, user.target) };
                DropDownOption::new(&user.username, label, chosen.as_ref() == Some(&user.username))
            })
            .collect::<Vec<_>>()
    });

    let on_select = {
        let chosen = chosen.setter();
        Callback::from(move |(_, selection): (String, DropDownSelection)| {
            chosen.set(match selection {
                DropDownSelection::Single(username) => Some(username),
                DropDownSelection::Empty | DropDownSelection::Multi(_) => None,
            });
        })
    };

    let open = {
        let (chosen, opening) = ((*chosen).clone(), opening.setter());
        let (services, translate) = (services.clone(), translate.clone());
        Callback::from(move |_: String| {
            let Some(username) = chosen.clone() else { return };
            // The player replaces the page. Asked by the browser, a "stay" would come after the sign-in changed.
            if has_unsaved_changes() {
                services.toastr.error(translate.t("MESSAGES.WEB_PLAYER_UNSAVED_CHANGES"));
                return;
            }
            let (opening, services, translate) = (opening.clone(), services.clone(), translate.clone());
            opening.set(true);
            spawn_local(async move {
                if let Ok(Some(user)) = WebPlayerService::new().open_as(&username).await {
                    // An edit may have started while the server answered.
                    if has_unsaved_changes() {
                        services.toastr.error(translate.t("MESSAGES.WEB_PLAYER_UNSAVED_CHANGES"));
                        opening.set(false);
                        return;
                    }
                    set_local_storage_item(LAST_USER_KEY, &username);
                    play_as_user(&user.token);
                } else {
                    services.toastr.error(translate.t("MESSAGES.WEB_PLAYER_OPEN_FAILED"));
                    opening.set(false);
                }
            });
        })
    };

    let content = match &*users {
        None => html! { <LoadingIndicator loading={true} /> },
        Some(Err(())) => html! { <p>{ translate.t("MESSAGES.WEB_PLAYER_USERS_FAILED") }</p> },
        Some(Ok(users)) if users.is_empty() => html! { <p>{ translate.t("MESSAGES.WEB_PLAYER_NO_USERS") }</p> },
        Some(Ok(_)) => html! {
            <>
                <p>{ translate.t("MESSAGES.WEB_PLAYER_CHOOSE_USER") }</p>
                <div class="tp__web-player-choice__form">
                    <Select name="web_player_user" aria_label={Some(translate.t("LABEL.USER"))} searchable={true}
                        options={Rc::clone(&options)} {on_select} />
                    <TextButton class="primary" name="open_web_player" icon="PlayArrowOutline"
                        title={translate.t("LABEL.WEB_PLAYER_OPEN")} disabled={chosen.is_none() || *opening}
                        onclick={open} />
                </div>
                <p class="tp__web-player-choice__note">{ translate.t("MESSAGES.WEB_PLAYER_USER_MISSING") }</p>
            </>
        },
    };
    html! {
        <div class="tp__web-player-choice tp__list-view">
            <PageHeader title={translate.t("LABEL.WEB_PLAYER")} />
            { content }
        </div>
    }
}

#[cfg(test)]
mod tests {
    use super::preselected;
    use shared::model::WebPlayerUserDto;

    #[test]
    fn the_last_user_is_chosen_again_while_the_player_can_be_opened_as_them() {
        let users = |names: &[&str]| {
            let user = |name: &&str| WebPlayerUserDto { username: name.to_string(), target: "main".to_string() };
            names.iter().map(user).collect::<Vec<_>>()
        };

        assert_eq!(preselected(&users(&["anna", "zoe"]), Some("zoe")).as_deref(), Some("zoe"));
        assert_eq!(preselected(&users(&["anna", "zoe"]), Some("gone")), None);
        assert_eq!(preselected(&users(&["anna", "zoe"]), None), None);
        assert_eq!(preselected(&users(&["anna"]), Some("gone")).as_deref(), Some("anna"));
        assert_eq!(preselected(&[], Some("zoe")), None);
    }
}
