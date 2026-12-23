use crate::{
    app::components::{
        bouquet_editor::{chosen_channels::ChosenChannels, BouquetEditor, BouquetOrigins, BouquetSelection},
        LoadingIndicator, RadioButtonGroup, TextButton,
    },
    hooks::use_service_context,
    i18n::use_translation,
    services::TargetBouquetService,
};
use shared::model::{
    permission::Permission, ChosenChannelDto, OverrideItemKind, PlaylistClusterBouquetDto,
    PlaylistClusterCategoriesDto, TargetBouquetDto, TargetBouquetMode, TargetBouquetStreamEventDto, XtreamCluster,
};
use std::{
    cell::RefCell,
    collections::{HashMap, HashSet},
    rc::Rc,
};
use wasm_bindgen_futures::spawn_local;
use yew::prelude::*;

type ClusterGroups = HashMap<XtreamCluster, HashSet<String>>;
type ClusterOrigins = HashMap<XtreamCluster, HashMap<String, HashSet<String>>>;

fn finish_catalog(groups: ClusterGroups) -> PlaylistClusterCategoriesDto {
    let finish = |cluster| {
        groups.get(&cluster).map(|values| {
            let mut values: Vec<String> = values.iter().cloned().collect();
            values.sort_unstable();
            values
        })
    };
    PlaylistClusterCategoriesDto {
        live: finish(XtreamCluster::Live).filter(|values| !values.is_empty()),
        vod: finish(XtreamCluster::Video).filter(|values| !values.is_empty()),
        series: finish(XtreamCluster::Series).filter(|values| !values.is_empty()),
    }
}

fn finish_origins(origins: ClusterOrigins) -> BouquetOrigins {
    origins
        .into_iter()
        .map(|(cluster, groups)| {
            let groups = groups
                .into_iter()
                .map(|(name, inputs)| {
                    let mut inputs: Vec<String> = inputs.into_iter().collect();
                    inputs.sort_unstable();
                    (name, inputs)
                })
                .collect();
            (cluster, groups)
        })
        .collect()
}

fn unavailable_groups(
    bouquet: Option<&PlaylistClusterBouquetDto>,
    categories: &PlaylistClusterCategoriesDto,
) -> Vec<(XtreamCluster, String)> {
    let mut unavailable = Vec::new();
    let mut collect = |cluster, selected: Option<&Vec<String>>, available: Option<&Vec<String>>| {
        let available: HashSet<&str> = available.into_iter().flatten().map(String::as_str).collect();
        unavailable.extend(
            selected
                .into_iter()
                .flatten()
                .filter(|name| !available.contains(name.as_str()))
                .cloned()
                .map(|name| (cluster, name)),
        );
    };
    if let Some(bouquet) = bouquet {
        collect(XtreamCluster::Live, bouquet.live.as_ref(), categories.live.as_ref());
        collect(XtreamCluster::Video, bouquet.vod.as_ref(), categories.vod.as_ref());
        collect(XtreamCluster::Series, bouquet.series.as_ref(), categories.series.as_ref());
    }
    unavailable.sort_unstable_by(|left, right| (left.0 as u8).cmp(&(right.0 as u8)).then_with(|| left.1.cmp(&right.1)));
    unavailable
}

/// Selecting all groups means "no restriction", which single channels of the same kind would turn into "only these
/// channels". Such a kind is saved with its groups by name.
fn keep_groups_next_to_channels(
    mut groups: PlaylistClusterBouquetDto,
    categories: &PlaylistClusterCategoriesDto,
    channels: &[ChosenChannelDto],
) -> PlaylistClusterBouquetDto {
    for (kind, chosen, available) in [
        (OverrideItemKind::Live, &mut groups.live, &categories.live),
        (OverrideItemKind::Vod, &mut groups.vod, &categories.vod),
        (OverrideItemKind::Series, &mut groups.series, &categories.series),
    ] {
        if chosen.is_none() && channels.iter().any(|channel| channel.kind == kind) {
            chosen.clone_from(available);
        }
    }
    groups
}

#[derive(Properties, PartialEq)]
pub struct TargetBouquetViewProps {
    pub target_name: String,
    pub on_back: Callback<()>,
}

#[component]
pub fn TargetBouquetView(props: &TargetBouquetViewProps) -> Html {
    let translate = use_translation();
    let services = use_service_context();
    let can_write = services.auth.has_permission(Permission::PlaylistWrite);

    let is_loading_groups = use_state(|| false);
    let categories = use_state(PlaylistClusterCategoriesDto::default);
    let origins = use_state(BouquetOrigins::default);
    let warnings = use_state(Vec::<String>::new);
    let active_bouquet = use_state(|| Option::<TargetBouquetDto>::None);
    let bouquet_mode = use_state(TargetBouquetMode::default);
    let pending_selection = use_mut_ref(BouquetSelection::default);
    let selection_has_changed = use_state(|| false);
    let has_unsaved_changes = use_state(|| false);
    let reload_nonce = use_state(|| 0_u64);
    let request_generation = use_mut_ref(|| 0_u64);
    let channels = use_state(Rc::<Vec<ChosenChannelDto>>::default);
    let channels_nonce = use_state(|| 0_u64);

    {
        let (channels, services) = (channels.clone(), services.clone());
        use_effect_with((props.target_name.clone(), *reload_nonce, *channels_nonce), move |(target_name, _, _)| {
            let is_current = Rc::new(std::cell::Cell::new(true));
            let (target_name, is_shown) = (target_name.clone(), Rc::clone(&is_current));
            spawn_local(async move {
                let loaded = TargetBouquetService::fetch_channels(&target_name).await;
                if !is_shown.get() {
                    return;
                }
                match loaded {
                    Ok(loaded) => channels.set(Rc::new(loaded)),
                    Err(err) => services.toastr.error(err.to_string()),
                }
            });
            move || is_current.set(false)
        });
    }

    {
        let target_name = props.target_name.clone();
        let reload = *reload_nonce;
        let is_loading_groups = is_loading_groups.clone();
        let categories = categories.clone();
        let origins = origins.clone();
        let warnings = warnings.clone();
        let active_bouquet = active_bouquet.clone();
        let bouquet_mode = bouquet_mode.clone();
        let pending_selection = pending_selection.clone();
        let selection_has_changed = selection_has_changed.clone();
        let has_unsaved_changes = has_unsaved_changes.clone();
        let request_generation = request_generation.clone();
        let services = services.clone();

        use_effect_with((target_name, reload), move |(target_name, _)| {
            let generation = {
                let mut current = request_generation.borrow_mut();
                *current = current.wrapping_add(1);
                *current
            };
            let abort_controller = web_sys::AbortController::new().ok();
            let abort_on_cleanup = abort_controller.clone();
            let cleanup = move || {
                if let Some(controller) = abort_on_cleanup {
                    controller.abort();
                }
            };
            let target_name = target_name.clone();
            is_loading_groups.set(true);
            categories.set(PlaylistClusterCategoriesDto::default());
            origins.set(BouquetOrigins::default());
            warnings.set(Vec::new());
            active_bouquet.set(None);
            bouquet_mode.set(TargetBouquetMode::default());
            has_unsaved_changes.set(false);

            spawn_local(async move {
                let mut loaded_groups = ClusterGroups::new();
                let mut loaded_origins = ClusterOrigins::new();
                let mut loaded_warnings = Vec::new();
                let mut selection = None;

                let abort_signal = abort_controller.map(|controller| controller.signal());
                let result =
                    TargetBouquetService::fetch_target_bouquet_stream(
                        &target_name,
                        abort_signal,
                        |event| match event {
                            TargetBouquetStreamEventDto::Selection { bouquet } => selection = bouquet,
                            TargetBouquetStreamEventDto::InputChunk { input, cluster, groups, .. } => {
                                for group in groups {
                                    loaded_groups.entry(cluster).or_default().insert(group.clone());
                                    loaded_origins
                                        .entry(cluster)
                                        .or_default()
                                        .entry(group)
                                        .or_default()
                                        .insert(input.clone());
                                }
                            }
                            TargetBouquetStreamEventDto::InputWarning { message, .. } => loaded_warnings.push(message),
                            _ => {}
                        },
                    )
                    .await;

                if *request_generation.borrow() != generation {
                    return;
                }
                match result {
                    Ok(()) => {
                        categories.set(finish_catalog(loaded_groups));
                        origins.set(finish_origins(loaded_origins));
                        warnings.set(loaded_warnings);
                        bouquet_mode
                            .set(selection.as_ref().map_or_else(TargetBouquetMode::default, |value| value.mode));
                        active_bouquet.set(selection);
                        *pending_selection.borrow_mut() = BouquetSelection::default();
                        selection_has_changed.set(false);
                    }
                    Err(err) => {
                        let message = format!("Failed to load target bouquet: {err}");
                        warnings.set(vec![message.clone()]);
                        services.toastr.error(message);
                    }
                }
                is_loading_groups.set(false);
            });

            cleanup
        });
    }

    let on_selection_change = {
        let pending_selection = pending_selection.clone();
        let selection_has_changed = selection_has_changed.clone();
        let has_unsaved_changes = has_unsaved_changes.clone();
        Callback::from(move |sel: Rc<RefCell<BouquetSelection>>| {
            *pending_selection.borrow_mut() = sel.borrow().clone();
            selection_has_changed.set(true);
            has_unsaved_changes.set(true);
        })
    };

    let on_selection_initialize = {
        let pending_selection = pending_selection.clone();
        Callback::from(move |selection: Rc<RefCell<BouquetSelection>>| {
            *pending_selection.borrow_mut() = selection.borrow().clone();
        })
    };

    let on_mode_change = {
        let bouquet_mode = bouquet_mode.clone();
        let active_bouquet = active_bouquet.clone();
        let pending_selection = pending_selection.clone();
        let selection_has_changed = selection_has_changed.clone();
        let categories = categories.clone();
        let has_unsaved_changes = has_unsaved_changes.clone();
        Callback::from(move |selections: Rc<Vec<String>>| {
            let mode = match selections.first().map(String::as_str) {
                Some("blacklist") => TargetBouquetMode::Blacklist,
                _ => TargetBouquetMode::Whitelist,
            };
            if mode != *bouquet_mode {
                if *selection_has_changed {
                    let groups = pending_selection.borrow().to_target_dto(&categories, mode);
                    active_bouquet.set(Some(TargetBouquetDto::new(mode, groups)));
                    selection_has_changed.set(false);
                }
                bouquet_mode.set(mode);
                has_unsaved_changes.set(true);
            }
        })
    };

    let handle_save = {
        let target_name = props.target_name.clone();
        let pending_selection = pending_selection.clone();
        let selection_has_changed = selection_has_changed.clone();
        let categories = categories.clone();
        let active_bouquet = active_bouquet.clone();
        let bouquet_mode = bouquet_mode.clone();
        let reload_nonce = reload_nonce.clone();
        let services = services.clone();
        let translate = translate.clone();
        let channels = channels.clone();

        Callback::from(move |_: String| {
            let groups = if *selection_has_changed {
                let groups = pending_selection.borrow().to_target_dto(&categories, *bouquet_mode);
                keep_groups_next_to_channels(groups, &categories, &channels)
            } else {
                active_bouquet.as_ref().map_or_else(PlaylistClusterBouquetDto::default, |value| value.groups.clone())
            };
            let bouquet = TargetBouquetDto::new(*bouquet_mode, groups);
            let services_state = services.clone();
            let translate_state = translate.clone();
            let reload_nonce_state = reload_nonce.clone();
            let target_name = target_name.clone();

            spawn_local(async move {
                match TargetBouquetService::save_target_bouquet(&target_name, &bouquet).await {
                    Ok(()) => {
                        services_state.toastr.success(translate_state.t("MESSAGES.SAVE.BOUQUET.SUCCESS"));
                        reload_nonce_state.set(reload_nonce_state.wrapping_add(1));
                    }
                    Err(err) => services_state.toastr.error(format!("Failed to save target bouquet: {err}")),
                }
            });
        })
    };

    let handle_reset = {
        let target_name = props.target_name.clone();
        let reload_nonce = reload_nonce.clone();
        let services = services.clone();
        let translate = translate.clone();

        Callback::from(move |_: String| {
            let services_state = services.clone();
            let translate_state = translate.clone();
            let reload_nonce_state = reload_nonce.clone();
            let target_name = target_name.clone();

            spawn_local(async move {
                match TargetBouquetService::delete_target_bouquet(&target_name).await {
                    Ok(()) => {
                        services_state.toastr.success(translate_state.t("MESSAGES.RESET.BOUQUET.SUCCESS"));
                        reload_nonce_state.set(reload_nonce_state.wrapping_add(1));
                    }
                    Err(err) => services_state.toastr.error(format!("Failed to reset bouquet: {err}")),
                }
            });
        })
    };

    let handle_refresh = {
        let reload_nonce = reload_nonce.clone();
        Callback::from(move |_: String| reload_nonce.set(reload_nonce.wrapping_add(1)))
    };

    let unavailable = unavailable_groups(active_bouquet.as_ref().map(|value| &value.groups), &categories);
    let selected_mode = Rc::new(vec![match *bouquet_mode {
        TargetBouquetMode::Whitelist => "whitelist".to_string(),
        TargetBouquetMode::Blacklist => "blacklist".to_string(),
    }]);

    html! {
        <div class="tp__target-bouquet-view">
            <div class="tp__target-bouquet-view__header">
                <div class="tp__target-bouquet-view__title">
                    <TextButton
                        name="Back"
                        title={translate.t("LABEL.BACK")}
                        icon="Back"
                        class="tertiary"
                        onclick={props.on_back.reform(|_: String| ())}
                    />
                    <h2>{ format!("{} · {}", translate.t("LABEL.BOUQUETS"), props.target_name) }</h2>
                </div>
                <div class="tp__target-bouquet-view__actions">
                    <TextButton
                        name="Refresh"
                        hint={translate.t("LABEL.REFRESH")}
                        title={translate.t("LABEL.REFRESH")}
                        icon="Refresh"
                        onclick={handle_refresh}
                    />
                    <TextButton
                        name="Reset"
                        title={translate.t("LABEL.RESET")}
                        icon="Trash"
                        disabled={!can_write}
                        onclick={handle_reset}
                    />
                    <TextButton
                        name="Save"
                        title={translate.t("LABEL.SAVE")}
                        icon="Save"
                        class="primary"
                        disabled={!can_write || !*has_unsaved_changes}
                        onclick={handle_save}
                    />
                </div>
            </div>

            { if warnings.is_empty() {
                html! {}
            } else {
                html! {
                    <div class="tp__target-bouquet-view__warnings">
                        { for warnings.iter().map(|w| html! {
                            <div class="tp__target-bouquet-view__warning-item">
                                <span class="tp__target-bouquet-view__warning-icon">{ "⚠️" }</span>
                                <span>{ w }</span>
                            </div>
                        }) }
                    </div>
                }
            } }

            { if *is_loading_groups {
                html! { <LoadingIndicator loading={true} /> }
            } else {
                html! {
                    <div class="tp__target-bouquet-view__editor-container">
                        <p class="tp__target-bouquet-view__notice">
                            { translate.t("MESSAGES.TARGET_BOUQUET.CHANGES_APPLY_ON_UPDATE") }
                        </p>
                        <div class="tp__target-bouquet-view__mode">
                            <strong>{ translate.t("LABEL.SELECTION_MODE") }</strong>
                            <RadioButtonGroup
                                multi_select={false}
                                none_allowed={false}
                                on_select={on_mode_change}
                                options={Rc::new(vec!["whitelist".to_string(), "blacklist".to_string()])}
                                labels={Rc::new(vec![
                                    translate.t("LABEL.WHITELIST_INCLUDE_SELECTED"),
                                    translate.t("LABEL.BLACKLIST_EXCLUDE_SELECTED"),
                                ])}
                                selected={selected_mode}
                            />
                        </div>
                        { if unavailable.is_empty() { html! {} } else { html! {
                            <div class="tp__target-bouquet-view__unavailable">
                                <strong>{ translate.t("MESSAGES.TARGET_BOUQUET.UNAVAILABLE_GROUPS") }</strong>
                                { for unavailable.iter().map(|(cluster, name)| html! {
                                    <span>{ format!("{cluster}: {name}") }</span>
                                }) }
                            </div>
                        } } }
                        if *bouquet_mode == TargetBouquetMode::Whitelist || !channels.is_empty() {
                            <ChosenChannels
                                target_name={props.target_name.clone()}
                                channels={(*channels).clone()}
                                has_groups={active_bouquet.as_ref().is_some_and(|value| {
                                    let groups = &value.groups;
                                    [&groups.live, &groups.vod, &groups.series].into_iter().flatten().any(|names| !names.is_empty())
                                })}
                                {can_write}
                                on_changed={let nonce = channels_nonce.clone(); move |()| nonce.set(nonce.wrapping_add(1))}
                            />
                        }
                        <BouquetEditor
                            categories={Some((*categories).clone())}
                            bouquet={active_bouquet.as_ref().map(|value| value.groups.clone())}
                            select_all_when_unrestricted={*bouquet_mode == TargetBouquetMode::Whitelist}
                            origins={Some(Rc::new((*origins).clone()))}
                            on_change={on_selection_change}
                            on_initialize={on_selection_initialize}
                        />
                    </div>
                }
            } }
        </div>
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn all_groups_next_to_a_channel_are_saved_by_name() {
        let categories = PlaylistClusterCategoriesDto {
            live: Some(vec!["Kids".to_string(), "News".to_string()]),
            vod: Some(vec!["Action".to_string()]),
            series: None,
        };
        let channel = ChosenChannelDto {
            input: "a".to_string(),
            kind: OverrideItemKind::Live,
            id: "1".to_string(),
            name: "One".to_string(),
            state: shared::model::OverrideEntryState::Active,
        };
        let groups = keep_groups_next_to_channels(PlaylistClusterBouquetDto::default(), &categories, &[channel]);
        assert_eq!((groups.live, groups.vod), (categories.live, None));
    }

    #[test]
    fn unavailable_selection_is_preserved_for_display() {
        let bouquet = PlaylistClusterBouquetDto {
            live: Some(vec!["News".to_string(), "Temporary".to_string()]),
            vod: None,
            series: None,
        };
        let categories = PlaylistClusterCategoriesDto { live: Some(vec!["News".to_string()]), vod: None, series: None };

        assert_eq!(unavailable_groups(Some(&bouquet), &categories), vec![(XtreamCluster::Live, "Temporary".into())]);
    }
}
