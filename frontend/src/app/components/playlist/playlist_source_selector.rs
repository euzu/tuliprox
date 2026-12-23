use crate::{
    app::{
        components::{
            collect_provider_buttons,
            input::Input,
            playlist::source_selector_common::{build_source_type_options, source_selection_callback, submit_on_enter},
            Card, CollapsePanel, NoSubmitForm, Panel, PlaylistContext, RadioButtonGroup, TextButton,
        },
        context::PlaylistExplorerContext,
    },
    hooks::use_service_context,
    html_if,
    i18n::use_translation,
    model::{BusyStatus, DialogResult, EventMessage, ExplorerSourceType},
    services::DialogService,
};
use shared::{
    model::{ConfigTargetDto, InputType, PlaylistRequest, PlaylistRequestM3u, PlaylistRequestXtream},
    utils::Internable,
};
use std::rc::Rc;
use web_sys::HtmlInputElement;
use yew::{platform::spawn_local, prelude::*};

/// The name of the target with `id`, when it is in `targets`.
fn target_name_for_id<'a>(targets: impl IntoIterator<Item = &'a ConfigTargetDto>, id: u16) -> Option<String> {
    targets.into_iter().find(|target| target.id == id).map(|target| target.name.clone())
}

/// The id the target called `captured_name` has now. Target ids follow the configuration
/// order, so a reordered target keeps its name but gets another id; resolving by name
/// after an intervening change keeps the download with the target the user picked.
fn resolve_target_after_confirm<'a>(
    captured_name: Option<&str>,
    targets: impl IntoIterator<Item = &'a ConfigTargetDto>,
) -> Option<u16> {
    let name = captured_name?;
    targets.into_iter().find(|target| target.name == name).map(|target| target.id)
}

#[derive(Properties, PartialEq, Clone)]
pub struct PlaylistSourceSelectorProps {
    #[prop_or_default]
    pub hide_title: bool,
    #[prop_or_default]
    pub source_types: Option<Vec<ExplorerSourceType>>,
    #[prop_or_default]
    pub on_select: Option<Callback<PlaylistRequest>>,
}

#[component]
pub fn PlaylistSourceSelector(props: &PlaylistSourceSelectorProps) -> Html {
    let translate = use_translation();
    let services_ctx = use_service_context();
    let playlist_ctx = use_context::<PlaylistContext>().expect("Playlist context not found");
    // Latest context values for callbacks built by an earlier render.
    let playlist_ctx_latest = use_mut_ref(|| playlist_ctx.clone());
    *playlist_ctx_latest.borrow_mut() = playlist_ctx.clone();
    let playlist_explorer_ctx = use_context::<PlaylistExplorerContext>();
    let dialog = use_context::<DialogService>();
    let active_source = use_state(|| ExplorerSourceType::Hosted);
    let loading = use_state(|| false);
    let picker_expanded = use_state(|| true);
    let custom_provider = use_state(|| InputType::Xtream);
    let username_ref = use_node_ref();
    let password_ref = use_node_ref();
    let url_ref = use_node_ref();
    let source_types = use_memo(props.source_types.clone(), |st| {
        build_source_type_options(
            st,
            &[ExplorerSourceType::Hosted, ExplorerSourceType::Provider, ExplorerSourceType::Custom],
        )
    });

    let handle_source_select = source_selection_callback(active_source.clone());

    let has_playlist = playlist_explorer_ctx.as_ref().is_some_and(|c| (*c.playlist).is_some());
    {
        let picker_expanded = picker_expanded.clone();
        use_effect_with(has_playlist, move |&has_pl| {
            if has_pl {
                picker_expanded.set(false);
            }
            || ()
        });
    }

    let channel_order_dirty = playlist_explorer_ctx.as_ref().map(|ctx| Rc::clone(&ctx.channel_order_dirty));
    let handle_source_download = {
        let services = services_ctx.clone();
        let set_loading = loading.clone();
        if let Some(on_select) = &props.on_select {
            let on_select = on_select.clone();
            Callback::from(move |request: PlaylistRequest| on_select.emit(request))
        } else {
            let playlist_explorer_ctx_clone =
                playlist_explorer_ctx.expect("PlaylistExplorer context not found").clone();
            let translate = translate.clone();
            let playlist_ctx_latest = playlist_ctx_latest.clone();
            Callback::from(move |request: PlaylistRequest| {
                let current = playlist_ctx_latest.borrow().clone();
                if matches!(request, PlaylistRequest::Target(_)) && current.revision.is_none() {
                    return;
                }
                let revision = current.revision;
                let sources = current.sources;
                if !*set_loading {
                    let revision = revision.clone();
                    let services = services.clone();
                    let playlist_explorer_ctx_clone = playlist_explorer_ctx_clone.clone();
                    let translate = translate.clone();
                    set_loading.set(true);
                    playlist_explorer_ctx_clone.error.set(None);
                    services.event.broadcast(EventMessage::Busy(BusyStatus::Show));
                    let set_loading = set_loading.clone();
                    let req = request;
                    let target_name = match &req {
                        PlaylistRequest::Target(id) => sources.as_ref().as_ref().and_then(|rows| {
                            rows.iter()
                                .flat_map(|(_, targets)| targets)
                                .find(|target| target.id == *id)
                                .map(|target| target.name.clone())
                        }),
                        _ => None,
                    };
                    spawn_local(async move {
                        let res =
                            services.playlist.get_playlist_categories_for_explorer(&req, revision.as_deref()).await;
                        playlist_explorer_ctx_clone.target_name.set(target_name);
                        match res {
                            Ok(playlist) => {
                                playlist_explorer_ctx_clone.playlist.set(playlist);
                                playlist_explorer_ctx_clone.error.set(None);
                                let next_gen = (*playlist_explorer_ctx_clone.load_generation).wrapping_add(1);
                                playlist_explorer_ctx_clone.load_generation.set(next_gen);
                            }
                            Err(err) => {
                                playlist_explorer_ctx_clone.playlist.set(None);
                                playlist_explorer_ctx_clone.error.set(Some(err.to_string()));
                                services.toastr.error(translate.t("MESSAGES.PLAYLIST_EXPLORER.FETCH_FAILED"));
                            }
                        }
                        playlist_explorer_ctx_clone.playlist_request.set(Some(req));
                        set_loading.set(false);
                        services.event.broadcast(EventMessage::Busy(BusyStatus::Hide));
                    });
                }
            })
        }
    };

    // Another source closes the channel order; an unsaved order asks first.
    let handle_source_download = {
        let translate = translate.clone();
        let services = services_ctx.clone();
        let playlist_ctx_latest = playlist_ctx_latest.clone();
        Callback::from(move |request: PlaylistRequest| {
            let is_dirty = channel_order_dirty.as_ref().is_some_and(|dirty| *dirty.borrow());
            // Keep the picked target by name: its numeric id follows the configuration
            // order and can point at another target once the config is reloaded while
            // the confirmation dialog is open.
            let target_name = match &request {
                PlaylistRequest::Target(id) => {
                    let current = playlist_ctx_latest.borrow().clone();
                    current.sources.as_ref().as_ref().and_then(|rows| {
                        target_name_for_id(rows.iter().flat_map(|(_, targets)| targets).map(|target| &**target), *id)
                    })
                }
                _ => None,
            };
            let is_target = matches!(request, PlaylistRequest::Target(_));
            let Some(dialog) = dialog.clone().filter(|_| is_dirty) else {
                handle_source_download.emit(request);
                return;
            };
            let title = translate.t("MESSAGES.PLAYLIST_EXPLORER.CHANNEL_ORDER_DISCARD_CONFIRM");
            let handle_source_download = handle_source_download.clone();
            let playlist_ctx_latest = playlist_ctx_latest.clone();
            let services = services.clone();
            let translate = translate.clone();
            spawn_local(async move {
                if dialog.confirm(&title).await == DialogResult::Ok {
                    if is_target {
                        let current = playlist_ctx_latest.borrow().clone();
                        let resolved = current.sources.as_ref().as_ref().and_then(|rows| {
                            resolve_target_after_confirm(
                                target_name.as_deref(),
                                rows.iter().flat_map(|(_, targets)| targets).map(|target| &**target),
                            )
                        });
                        match resolved {
                            Some(id) => handle_source_download.emit(PlaylistRequest::Target(id)),
                            None => services.toastr.error(translate.t("MESSAGES.TARGET_NOT_EXISTS")),
                        }
                    } else {
                        handle_source_download.emit(request);
                    }
                }
            });
        })
    };

    let handle_custom_source = {
        let services = services_ctx.clone();
        let translate = translate.clone();
        let set_custom_provider = custom_provider.clone();
        let handle_source_download = handle_source_download.clone();
        let u_ref = username_ref.clone();
        let p_ref = password_ref.clone();
        let url_ref = url_ref.clone();
        Callback::from(move |_| {
            let is_xtream = matches!(*set_custom_provider, InputType::Xtream);
            let url = if let Some(input) = url_ref.cast::<HtmlInputElement>() {
                input.value().trim().to_owned()
            } else {
                services.toastr.error(translate.t("MESSAGES.PLAYLIST_UPDATE.URL_MANDATORY"));
                return;
            };

            let mut valid = true;
            if url.is_empty() {
                services.toastr.error(translate.t("MESSAGES.PLAYLIST_UPDATE.URL_MANDATORY"));
                valid = false;
            }
            let (username, password) = if is_xtream {
                let (username, password) = match (u_ref.cast::<HtmlInputElement>(), p_ref.cast::<HtmlInputElement>()) {
                    (Some(u), Some(p)) => (u.value().trim().to_owned(), p.value().trim().to_owned()),
                    _ => (String::new(), String::new()),
                };

                if username.is_empty() || password.is_empty() {
                    services.toastr.error(translate.t("MESSAGES.PLAYLIST_UPDATE.USERNAME_PASSWORD_MANDATORY"));
                    valid = false;
                }
                (Some(username), Some(password))
            } else {
                (None, None)
            };

            if valid {
                let request = if is_xtream {
                    PlaylistRequest::CustomXtream(PlaylistRequestXtream {
                        username: username.unwrap_or_default(),
                        password: password.unwrap_or_default(),
                        url,
                    })
                } else {
                    PlaylistRequest::CustomM3u(PlaylistRequestM3u { url })
                };
                handle_source_download.emit(request);
            }
        })
    };

    let handle_key_down = submit_on_enter(handle_custom_source.clone(), "custom".to_owned());

    let render_hosted = {
        let playlist_ctx_clone = playlist_ctx.clone();
        let handle_defined_source = handle_source_download.clone();
        move || {
            html! {
            <>
            {
                if let Some(data) = playlist_ctx_clone.sources.as_ref() {
                    html! {
                        <div class="tp__playlist-source-selector__source-list">
                            { for data.iter().flat_map(|(_inputs, targets)| targets)
                                .map(Rc::clone)
                                .map(|target| {
                                    let handle_click = handle_defined_source.clone();
                                    html! {
                                    <TextButton name={target.name.clone()} title={target.name.clone()} icon={"Download"}
                                    onclick={move |_| handle_click.emit(PlaylistRequest::Target(target.id))}/>
                                    }
                            })}
                        </div>
                    }
                } else {
                    html! {}
                }
            }
            </>
            }
        }
    };

    let render_provider = {
        let playlist_ctx_clone = playlist_ctx.clone();
        let handle_defined_source = handle_source_download.clone();
        move || {
            html! {
            <>
            {
                if let Some(data) = playlist_ctx_clone.sources.as_ref() {
                    html! {
                        <div class="tp__playlist-source-selector__source-list">
                            { for collect_provider_buttons(data.as_ref()).into_iter().map(|(name, id)| {
                                let handle_click = handle_defined_source.clone();
                                let input_name = name.to_string();
                                html! {
                                    <TextButton
                                        key={id}
                                        name={name.to_string()}
                                        title={name.to_string()}
                                        icon={"CloudDownload"}
                                        onclick={move |_| handle_click.emit(PlaylistRequest::Input(input_name.clone()))}
                                    />
                                }
                            })}
                        </div>
                    }
                } else {
                    html! {}
                }
            }
            </>
            }
        }
    };

    let render_custom = {
        let translate = translate.clone();
        let handle_custom_source = handle_custom_source.clone();
        let username_ref = username_ref.clone();
        let password_ref = password_ref.clone();
        let url_ref = url_ref.clone();
        let set_custom_provider = custom_provider.clone();
        let handle_key_down = handle_key_down.clone();
        move || {
            html! {
                <div class="tp__playlist-source-selector__source-custom">
                  <div class="tp__playlist-source-selector__source-custom-body">
                  <NoSubmitForm>
                  {
                    html_if!(matches!(*set_custom_provider, InputType::Xtream), {
                       <>
                        <Input
                            label={translate.t("LABEL.USERNAME")}
                            field_id={Some("PLAYLIST_SOURCE_SELECTOR.USERNAME".to_string())}
                            input_ref={username_ref}
                            name="username"
                            autocomplete={true}
                        />
                        <Input
                            label={translate.t("LABEL.PASSWORD")}
                            field_id={Some("PLAYLIST_SOURCE_SELECTOR.PASSWORD".to_string())}
                            input_ref={password_ref}
                            name="password"
                            hidden={true}
                            autocomplete={false}
                            onkeydown={handle_key_down.clone()}
                        />
                       </>
                      })
                  }
                    <Input
                        label={translate.t("LABEL.URL")}
                        field_id={Some("PLAYLIST_SOURCE_SELECTOR.URL".to_string())}
                        input_ref={url_ref}
                        name="url"
                        autocomplete={true}
                        onkeydown={handle_key_down}
                    />
                    <TextButton name={"custom"} title={translate.t("LABEL.DOWNLOAD")} icon={"CloudDownload"}
                       onclick={handle_custom_source}/>
                  </NoSubmitForm>
                  </div>
                </div>
            }
        }
    };

    let set_custom_provider_1 = custom_provider.clone();
    let set_custom_provider_2 = custom_provider.clone();

    html! {
      <div class="tp__playlist-source-selector tp__list-list">
        { html_if!(!props.hide_title, {
            <div class="tp__playlist-source-selector__header tp__list-list__header">
              <h1>{ translate.t("LABEL.SOURCES")}</h1>
            </div>
        })}
        <div class="tp__playlist-source-selector__body tp__list-list__body">
            <CollapsePanel
                class="tp__playlist-source-selector__source-picker"
                expanded={*picker_expanded}
                on_state_change={
                    let picker_expanded = picker_expanded.clone();
                    Callback::from(move |exp: bool| picker_expanded.set(exp))
                }
                title={translate.t("LABEL.SOURCE_PICKER")}
            >
               <Card>
                <div class="tp__playlist-source-selector__source-picker__header">
                    <RadioButtonGroup options={source_types.clone()}
                                  selected={Rc::new(vec![(*active_source).to_string()])}
                                  on_select={handle_source_select} />
                    {
                        html_if! {
                        *active_source == ExplorerSourceType::Custom,
                        {
                            <div class="tp__playlist-source-selector__source-custom-options">
                               <TextButton class={if matches!(*custom_provider, InputType::Xtream) {"active"} else {""} }
                                        name={"xtream_source"} title={translate.t("LABEL.XTREAM")} icon={"Playlist"}
                                        onclick={move |_| set_custom_provider_1.set(InputType::Xtream)}/>
                               <TextButton class={if matches!(*custom_provider, InputType::M3u) {"active"} else {""} }
                                        name={"m3u_source"} title={translate.t("LABEL.M3U")} icon={"Playlist"}
                                        onclick={move |_| set_custom_provider_2.set(InputType::M3u)}/>
                            </div>
                        }
                      }
                    }
                </div>
                <div class="tp__playlist-source-selector__source-picker__body">
                    <Panel value={ExplorerSourceType::Hosted.intern()} active={active_source.intern()}>
                        { render_hosted() }
                    </Panel>
                    <Panel value={ExplorerSourceType::Provider.intern()} active={active_source.intern()}>
                        { render_provider() }
                    </Panel>
                    <Panel value={ExplorerSourceType::Custom.intern()} active={active_source.intern()}>
                        { render_custom() }
                    </Panel>
                </div>
              </Card>
            </CollapsePanel>
        </div>
      </div>
    }
}

#[cfg(test)]
mod tests {
    use super::{resolve_target_after_confirm, target_name_for_id, ConfigTargetDto};

    fn target(id: u16, name: &str) -> ConfigTargetDto {
        ConfigTargetDto { id, name: name.to_string(), ..ConfigTargetDto::default() }
    }

    #[test]
    fn confirmation_keeps_the_named_target_after_a_reorder() {
        let before = [target(1, "A"), target(2, "B")];
        let captured = target_name_for_id(before.iter(), 1);
        assert_eq!(captured.as_deref(), Some("A"));
        // Another admin reordered the targets: B is now target 1, A is target 2.
        let after = [target(1, "B"), target(2, "A")];
        assert_eq!(resolve_target_after_confirm(captured.as_deref(), after.iter()), Some(2));
    }

    #[test]
    fn confirmation_cancels_when_the_named_target_is_gone() {
        let after = [target(1, "B")];
        assert_eq!(resolve_target_after_confirm(Some("A"), after.iter()), None);
        assert_eq!(resolve_target_after_confirm(None, after.iter()), None);
        assert_eq!(target_name_for_id(after.iter(), 9), None);
    }
}
