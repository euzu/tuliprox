use crate::{
    app::{
        components::{
            recording::{
                ensure_recording_available, epg_programme_to_prefill, target_name_for_id, EpgProgrammePrefillInput,
                PaddingBounds, RecordingForm,
            },
            use_plugin_ui, EpgSourceSelector, IconButton, NoContent, PageHeader, PluginSlot, Search, SplitPane,
        },
        context::{ConfigContext, PlaylistContext},
    },
    hooks::use_service_context,
    i18n::use_translation,
    model::{BusyStatus, DialogAction, DialogActions, DialogResult, EventMessage},
    services::{CreateRecordingTaskRequest, DialogService, RecordingService, RecordingSourceInput},
    utils::{is_mobile_viewport, set_timeout},
};
use serde_json::{json, Value};
use shared::model::{
    AppConfigDto, EpgChannelFilter, EpgGroupInfo, Permission, PlaylistEpgRequest, PluginChannelContextDto,
    PluginProgrammeContextDto, PluginSlotDto, SearchRequest, XtreamCluster,
};
use std::{cell::RefCell, rc::Rc, sync::Arc};
use web_sys::MouseEvent;
use yew::{
    component, html, platform::spawn_local, use_callback, use_context, use_effect_with, use_memo, use_mut_ref,
    use_state, Callback, Html,
};

mod grid;
mod group_list;
mod layout;
mod model;
mod row;

pub use grid::EpgGrid;
use group_list::EpgGroupList;
use model::{cached_offsets, filter_channel_indices, finish_load, EpgGridChannel, GridPaging, RequestSeq};
pub use model::{local_offset_secs, EpgGridModel, ModelRef};

/// Channels asked for per grid page; further pages follow on scroll.
const GRID_PAGE_ROWS: usize = 300;

/// One group load of a target.
struct GridLoad {
    target_id: u16,
    group: Arc<str>,
    filter: Option<EpgChannelFilter>,
}

/// The group load the next page belongs to, refreshed on every render for the stable callback.
#[derive(Clone)]
struct GridPageContext {
    target_id: u16,
    group: Arc<str>,
    filter: Option<EpgChannelFilter>,
    revision: Option<String>,
    /// The channels shown so far; a state handle in the callback would keep the ones of its first render.
    model: Option<ModelRef>,
}

/// Server-side form of the search; `None` when nothing is filtered.
fn epg_channel_filter(search: &SearchRequest) -> Option<EpgChannelFilter> {
    match search {
        SearchRequest::Clear => None,
        SearchRequest::Text(pattern, _) if pattern.trim().is_empty() => None,
        SearchRequest::Text(pattern, _) => Some(EpgChannelFilter::Text(pattern.clone())),
        SearchRequest::Regexp(pattern, _) => Some(EpgChannelFilter::Regexp(pattern.clone())),
    }
}

/// The playlist id when available. Full EPG rows leave it empty and carry
/// their EPG identity in `channel_id` so numeric EPG ids remain unambiguous.
/// The `epg-overlay` slot context: the focused channel and programme. It carries no URL.
fn overlay_context(channel: &EpgGridChannel, group: Option<&str>, programme: Option<usize>) -> Value {
    let channel_context = PluginChannelContextDto {
        virtual_id: channel.virtual_id.unwrap_or_default(),
        name: channel.title.to_string(),
        title: channel.title.to_string(),
        group: group.unwrap_or_default().to_owned(),
        item_type: "live".to_owned(),
        epg_channel_id: Some(channel.epg_id.to_string()),
        input_name: None,
    };
    let programme_context =
        programme.and_then(|index| channel.programmes.get(index)).map(|programme| PluginProgrammeContextDto {
            title: programme.title.to_string(),
            start: programme.start,
            stop: programme.stop,
            description: None,
            category: None,
        });
    json!({ "channel": channel_context, "programme": programme_context })
}

fn pending_program_source_id(channel: &EpgGridChannel) -> String {
    channel.virtual_id.map_or_else(String::new, |virtual_id| virtual_id.to_string())
}

fn recording_padding(config: Option<&AppConfigDto>) -> PaddingBounds {
    let rec = config.and_then(|cfg| cfg.config.video.as_ref()).and_then(|video| video.recording.as_ref());
    PaddingBounds {
        default_pre_roll_secs: rec.and_then(|c| c.default_pre_roll_secs).unwrap_or(0),
        max_pre_roll_secs: rec.map_or(900, |c| c.max_pre_roll_secs),
        default_post_roll_secs: rec.and_then(|c| c.default_post_roll_secs).unwrap_or(0),
        max_post_roll_secs: rec.map_or(1800, |c| c.max_post_roll_secs),
    }
}

#[component]
pub fn EpgView() -> Html {
    let services = use_service_context();
    let config_ctx = use_context::<ConfigContext>().expect("ConfigContext not found");
    let playlist_revision = use_context::<PlaylistContext>().and_then(|ctx| ctx.revision);
    let dialog = use_context::<DialogService>().expect("Dialog service not found");
    let translate = use_translation();
    let grid_model = use_state(|| None::<ModelRef>);
    let epg_request_seq = use_mut_ref(RequestSeq::default);
    let grid_paging = use_mut_ref(GridPaging::default);
    let grid_page_ctx = use_mut_ref(|| None::<GridPageContext>);
    let selected_epg_source = use_state(|| None::<PlaylistEpgRequest>);
    let hosted_target_name = use_state(|| None::<String>);
    let search_filter = use_state::<SearchRequest, _>(|| SearchRequest::Clear);
    // Playlist groups of a target source; the grid shows one group at a time.
    let groups = use_state(|| Rc::new(Vec::<EpgGroupInfo>::new()));
    let selected_group = use_state(|| None::<(u16, Arc<str>)>);
    let groups_ready = use_state(|| false);
    let group_index_missing = use_state(|| false);
    // Group the user chose last; kept across searches that temporarily hide it.
    let last_group = use_mut_ref(|| None::<Arc<str>>);
    // Bumped on every source selection; carried by the grid key below.
    let source_generation = use_state(|| 0u64);
    let resize_tick = use_state(|| 0u64);
    // The channel (by key) and programme (by index) a plugin overlay shows, set by a click.
    let focus = use_state(|| None::<(usize, Option<usize>)>);
    let plugin_ui = use_plugin_ui();
    let can_write_recordings = services.auth.has_permission(Permission::RecordingCreate);
    let is_admin_role = services.auth.is_admin();
    let is_hosted_epg = matches!(*selected_epg_source, Some(PlaylistEpgRequest::Target(_)));
    let stale_target = match *selected_epg_source {
        Some(PlaylistEpgRequest::Target(id)) => {
            let current = config_ctx.config.as_ref().and_then(|cfg| target_name_for_id(&cfg.sources, id, None));
            hosted_target_name.is_none() || current != *hosted_target_name
        }
        _ => false,
    };

    // The next-page load reads its group, filter and revision from here, so its callback can
    // stay stable while these change with source, group, search and playlist revision.
    *grid_page_ctx.borrow_mut() = match (&*selected_epg_source, &*selected_group) {
        (Some(PlaylistEpgRequest::Target(_)), Some((target_id, group))) if !stale_target => Some(GridPageContext {
            target_id: *target_id,
            group: Arc::clone(group),
            filter: epg_channel_filter(&search_filter),
            revision: playlist_revision.clone(),
            model: (*grid_model).clone(),
        }),
        _ => None,
    };

    let filtered = use_memo(((*grid_model).clone(), (*search_filter).clone()), |(model, filter)| {
        Rc::new(model.as_ref().map_or_else(Vec::new, |m| filter_channel_indices(&m.0, filter)))
    });

    // Loads the first page of one group of a target with the current search applied on the server.
    let load_grid = {
        let service_ctx = services.clone();
        let translate = translate.clone();
        let grid_model = grid_model.clone();
        let grid_paging = grid_paging.clone();
        let epg_request_seq = epg_request_seq.clone();
        let playlist_revision = playlist_revision.clone();
        Callback::from(move |request: GridLoad| {
            let Some(revision) = playlist_revision.clone() else { return };
            // Clearing the model makes the grid clear its scroll and viewport.
            grid_model.set(None);
            *grid_paging.borrow_mut() = GridPaging::default();
            let token = epg_request_seq.borrow_mut().begin();
            let service_ctx = service_ctx.clone();
            let translate = translate.clone();
            let grid_model = grid_model.clone();
            let grid_paging = grid_paging.clone();
            let epg_request_seq = epg_request_seq.clone();
            service_ctx.event.broadcast(EventMessage::Busy(BusyStatus::Show));
            spawn_local(async move {
                let page = service_ctx
                    .playlist
                    .get_epg_grid(
                        request.target_id,
                        request.group.to_string(),
                        request.filter,
                        &revision,
                        0,
                        GRID_PAGE_ROWS,
                    )
                    .await;
                // The timeout lets the busy indicator paint before the model build blocks the thread.
                set_timeout(
                    move || {
                        finish_load(
                            &epg_request_seq.borrow(),
                            token,
                            page,
                            |page| match page {
                                Ok(page) => {
                                    *grid_paging.borrow_mut() = GridPaging::new(page.next_offset);
                                    grid_model.set(page.rows.map(|rows| {
                                        ModelRef(Rc::new(EpgGridModel::from_grid_rows(
                                            &rows,
                                            cached_offsets(local_offset_secs),
                                        )))
                                    }));
                                }
                                Err(err) => {
                                    grid_model.set(None);
                                    service_ctx.toastr.error(format!("{}: {err}", translate.t("LABEL.EPG")));
                                }
                            },
                            || service_ctx.event.broadcast(EventMessage::Busy(BusyStatus::Hide)),
                        );
                    },
                    16,
                );
            });
        })
    };

    // Loads the next page of the shown group when the grid reaches its end. One page at a
    // time; a page of a superseded group, source, filter or revision is dropped by the
    // request sequence. A failed page keeps its offset and is tried again on the next
    // scroll to the end, which the grid reports only on scroll transitions.
    let load_more = {
        let service_ctx = services.clone();
        let grid_model = grid_model.setter();
        let grid_paging = grid_paging.clone();
        let grid_page_ctx = grid_page_ctx.clone();
        let epg_request_seq = epg_request_seq.clone();
        let translate = translate.clone();
        use_callback((), move |(), ()| {
            let Some(ctx) = grid_page_ctx.borrow().clone() else { return };
            let Some(revision) = ctx.revision.clone() else { return };
            let Some(offset) = grid_paging.borrow_mut().begin_next() else { return };
            let token = epg_request_seq.borrow_mut().begin();
            let service_ctx = service_ctx.clone();
            let translate = translate.clone();
            let grid_model = grid_model.clone();
            let grid_paging = grid_paging.clone();
            let epg_request_seq = epg_request_seq.clone();
            let grid_page_ctx = grid_page_ctx.clone();
            service_ctx.event.broadcast(EventMessage::Busy(BusyStatus::Show));
            spawn_local(async move {
                let page = service_ctx
                    .playlist
                    .get_epg_grid(ctx.target_id, ctx.group.to_string(), ctx.filter, &revision, offset, GRID_PAGE_ROWS)
                    .await;
                // The timeout lets the busy indicator paint before the model build blocks the thread.
                set_timeout(
                    move || {
                        finish_load(
                            &epg_request_seq.borrow(),
                            token,
                            page,
                            |page| match page {
                                Ok(page) => {
                                    grid_paging.borrow_mut().finish(page.next_offset);
                                    if let Some(rows) = page.rows {
                                        let shown = grid_page_ctx.borrow().as_ref().and_then(|ctx| ctx.model.clone());
                                        if let Some(model) = shown {
                                            let next = model.0.with_grid_page(&rows, cached_offsets(local_offset_secs));
                                            grid_model.set(Some(ModelRef(Rc::new(next))));
                                        }
                                    }
                                }
                                Err(err) => {
                                    grid_paging.borrow_mut().fail();
                                    service_ctx.toastr.error(format!("{}: {err}", translate.t("LABEL.EPG")));
                                }
                            },
                            || service_ctx.event.broadcast(EventMessage::Busy(BusyStatus::Hide)),
                        );
                    },
                    16,
                );
            });
        })
    };

    // Loads the groups of a target that have channels matching the search, then the grid of the
    // preferred group if it is still listed, else of the first one.
    let load_groups = {
        let service_ctx = services.clone();
        let translate = translate.clone();
        let grid_model = grid_model.clone();
        let epg_request_seq = epg_request_seq.clone();
        let groups = groups.clone();
        let selected_group = selected_group.clone();
        let groups_ready = groups_ready.clone();
        let group_index_missing = group_index_missing.clone();
        let last_group = last_group.clone();
        let load_grid = load_grid.clone();
        let playlist_revision = playlist_revision.clone();
        let grid_paging = grid_paging.clone();
        Callback::from(move |(target_id, filter, preferred): (u16, Option<EpgChannelFilter>, Option<Arc<str>>)| {
            let Some(revision) = playlist_revision.clone() else { return };
            let token = epg_request_seq.borrow_mut().begin();
            let service_ctx = service_ctx.clone();
            let translate = translate.clone();
            let grid_model = grid_model.clone();
            let epg_request_seq = epg_request_seq.clone();
            let groups = groups.clone();
            let selected_group = selected_group.clone();
            let groups_ready = groups_ready.clone();
            let group_index_missing = group_index_missing.clone();
            let last_group = last_group.clone();
            let load_grid = load_grid.clone();
            // The listed groups belong to the previous request until the new list arrives.
            groups_ready.set(false);
            grid_paging.borrow_mut().hold();
            let grid_paging = grid_paging.clone();
            service_ctx.event.broadcast(EventMessage::Busy(BusyStatus::Show));
            spawn_local(async move {
                let result = service_ctx.playlist.get_epg_groups(target_id, filter.clone(), &revision).await;
                let mut next_grid = None;
                finish_load(
                    &epg_request_seq.borrow(),
                    token,
                    result,
                    |result| match result {
                        Ok(Some(list)) => {
                            let chosen = preferred
                                .as_ref()
                                .and_then(|name| list.iter().find(|group| &group.name == name))
                                .or_else(|| list.first());
                            next_grid = chosen.map(|group| GridLoad {
                                target_id,
                                group: Arc::clone(&group.name),
                                filter: filter.clone(),
                            });
                            selected_group.set(next_grid.as_ref().map(|load| (target_id, Arc::clone(&load.group))));
                            // Without a search the shown group is the one to return to after a search.
                            if filter.is_none() {
                                *last_group.borrow_mut() = next_grid.as_ref().map(|load| Arc::clone(&load.group));
                            }
                            if next_grid.is_none() {
                                // The search matched no channel: nothing to show.
                                grid_model.set(None);
                            }
                            groups.set(Rc::new(list));
                            groups_ready.set(true);
                        }
                        Ok(None) => group_index_missing.set(true),
                        Err(err) => {
                            groups_ready.set(true);
                            grid_paging.borrow_mut().fail();
                            service_ctx.toastr.error(format!("{}: {err}", translate.t("LABEL.EPG_GROUPS")));
                        }
                    },
                    || service_ctx.event.broadcast(EventMessage::Busy(BusyStatus::Hide)),
                );
                // Started after `finish_load`, which holds the request sequence borrowed.
                if let Some(next_grid) = next_grid {
                    load_grid.emit(next_grid);
                }
            });
        })
    };

    let handle_search = {
        let search_filter = search_filter.clone();
        let load_groups = load_groups.clone();
        let last_group = last_group.clone();
        let group_target = match *selected_epg_source {
            Some(PlaylistEpgRequest::Target(target_id)) if !*group_index_missing && !stale_target => Some(target_id),
            _ => None,
        };
        Callback::from(move |req: SearchRequest| {
            let filter = epg_channel_filter(&req);
            search_filter.set(req);
            if let Some(target_id) = group_target {
                // Grouped targets search on the server across all groups, so groups without a
                // match disappear from the list.
                load_groups.emit((target_id, filter, last_group.borrow().clone()));
            }
            // Without a grouped target the new visible list makes the grid scroll to the top.
        })
    };

    let handle_select_source = {
        let service_ctx = services.clone();
        let grid_model = grid_model.clone();
        let search_filter = search_filter.clone();
        let epg_request_seq = epg_request_seq.clone();
        let selected_epg_source = selected_epg_source.clone();
        let groups = groups.clone();
        let selected_group = selected_group.clone();
        let groups_ready = groups_ready.clone();
        let group_index_missing = group_index_missing.clone();
        let last_group = last_group.clone();
        let load_groups = load_groups.clone();
        let hosted_target_name = hosted_target_name.clone();
        let config = config_ctx.config.clone();
        let set_generation = source_generation.setter();
        let generation = *source_generation;
        let grid_paging = grid_paging.clone();
        Callback::from(move |req: PlaylistEpgRequest| {
            hosted_target_name.set(match &req {
                PlaylistEpgRequest::Target(id) => {
                    config.as_ref().and_then(|cfg| target_name_for_id(&cfg.sources, *id, None))
                }
                _ => None,
            });
            // Everything of the previous source goes first, so its groups can never be selected
            // for the new source and its in-flight requests are superseded.
            selected_epg_source.set(Some(req.clone()));
            search_filter.set(SearchRequest::Clear);
            groups.set(Rc::new(Vec::new()));
            selected_group.set(None);
            groups_ready.set(false);
            group_index_missing.set(false);
            *last_group.borrow_mut() = None;
            // The new key remounts the grid, which clears its scroll and zoom.
            set_generation.set(generation + 1);
            grid_model.set(None);
            *grid_paging.borrow_mut() = GridPaging::default();

            if let PlaylistEpgRequest::Target(target_id) = req {
                load_groups.emit((target_id, None, None));
                return;
            }

            let token = epg_request_seq.borrow_mut().begin();
            let service_ctx = service_ctx.clone();
            let epg_request_seq = epg_request_seq.clone();
            service_ctx.event.broadcast(EventMessage::Busy(BusyStatus::Show));
            let grid_model = grid_model.clone();
            spawn_local(async move {
                let playlist_epg = service_ctx.playlist.get_playlist_epg(req, None).await;
                // The timeout lets the busy indicator paint before the model build blocks the thread.
                set_timeout(
                    move || {
                        finish_load(
                            &epg_request_seq.borrow(),
                            token,
                            playlist_epg,
                            |tv| {
                                grid_model.set(tv.map(|tv| {
                                    ModelRef(Rc::new(EpgGridModel::from_epg_tv(&tv, cached_offsets(local_offset_secs))))
                                }));
                            },
                            || service_ctx.event.broadcast(EventMessage::Busy(BusyStatus::Hide)),
                        );
                    },
                    16,
                );
            });
        })
    };

    let handle_select_group = {
        let selected_group = selected_group.clone();
        let groups_ready = groups_ready.clone();
        let last_group = last_group.clone();
        let load_grid = load_grid.clone();
        let filter = epg_channel_filter(&search_filter);
        Callback::from(move |group: Arc<str>| {
            if !*groups_ready || stale_target {
                return;
            }
            // The target comes from the current selection, never from a separately read source.
            let Some((target_id, current)) = (*selected_group).clone() else { return };
            if current == group {
                return;
            }
            selected_group.set(Some((target_id, Arc::clone(&group))));
            *last_group.borrow_mut() = Some(Arc::clone(&group));
            load_grid.emit(GridLoad { target_id, group, filter: filter.clone() });
        })
    };

    // The record callback is rebuilt only when one of its inputs changes, so `EpgRow`s keep
    // equal props across renders. Config and translation are compared by identity.
    let handle_record = {
        let dialog = dialog.clone();
        let services = services.clone();
        let config = config_ctx.config.clone();
        let translate_for_body = translate.clone();
        use_callback(
            (
                (*grid_model).clone(),
                (*selected_epg_source).clone(),
                config_ctx.config.as_ref().map(Rc::as_ptr),
                (*hosted_target_name).clone(),
                stale_target,
                translate.clone(),
                can_write_recordings,
                is_admin_role,
            ),
            move |(key, idx): (usize, usize), deps| {
                let (model, source, _, target_name, stale_target, _, can_write_recordings, is_admin_role) = deps;
                let translate = translate_for_body.clone();
                let Some(target_name) = target_name
                    .clone()
                    .filter(|_| matches!(source, Some(PlaylistEpgRequest::Target(_))) && !stale_target)
                else {
                    services.toastr.error(translate.t("MESSAGES.RECORDING.NO_TARGET"));
                    return;
                };
                let Some(channel) = model.as_ref().and_then(|m| m.0.channels.get(key)).cloned() else { return };
                let Some(programme) = channel.programmes.get(idx) else { return };
                let channel_name = (!channel.title.is_empty()).then(|| channel.title.to_string());
                let programme_title = programme.title.to_string();
                let (programme_start, programme_end) = (programme.start, programme.stop);
                let padding = recording_padding(config.as_deref());
                let (can_write_recordings, is_admin_role) = (*can_write_recordings, *is_admin_role);
                let dialog = dialog.clone();
                let services = services.clone();
                spawn_local(async move {
                    if !ensure_recording_available(&services, &translate).await {
                        return;
                    }
                    let source = RecordingSourceInput {
                        target_id: target_name,
                        virtual_id: pending_program_source_id(&channel),
                        cluster: XtreamCluster::Live,
                        input_name: String::new(),
                    };
                    let mut prefill = epg_programme_to_prefill(EpgProgrammePrefillInput {
                        source,
                        channel_id: Some(channel.epg_id.to_string()),
                        channel_name: channel_name.clone(),
                        programme_title,
                        programme_start,
                        programme_end,
                        padding,
                        episode: None,
                    });
                    if let Some(name) = channel_name {
                        prefill = prefill.with_channel_name(name);
                    }
                    let request_slot: Rc<RefCell<Option<CreateRecordingTaskRequest>>> = Rc::new(RefCell::new(None));
                    let on_submit = {
                        let request_slot = Rc::clone(&request_slot);
                        Callback::from(move |request: CreateRecordingTaskRequest| {
                            *request_slot.borrow_mut() = Some(request);
                        })
                    };
                    let body = html! {
                        <RecordingForm
                            prefill={prefill}
                            has_recording_manage={can_write_recordings}
                            is_admin_role={is_admin_role}
                            on_submit={on_submit}
                            on_cancel={Callback::from(|()| {})}
                        />
                    };
                    let actions = DialogActions {
                        left: Some(vec![DialogAction::new(
                            "cancel",
                            "LABEL.CANCEL",
                            DialogResult::Cancel,
                            Some("Close".to_owned()),
                            None,
                        )]),
                        right: vec![DialogAction::new_focused(
                            "record",
                            "LABEL.RECORD",
                            DialogResult::Ok,
                            Some("Record".to_owned()),
                            Some("primary".to_string()),
                        )],
                    };
                    if dialog.content(body, Some(actions), false).await != DialogResult::Ok {
                        return;
                    }
                    let Some(request) = request_slot.borrow_mut().take() else {
                        services.toastr.error(translate.t("MESSAGES.RECORDING.NO_REQUEST"));
                        return;
                    };
                    match RecordingService::new().create_task(request).await {
                        Ok(()) => services.toastr.success(translate.t("MESSAGES.RECORDING.QUEUED")),
                        Err(err) => services.toastr.error(err.to_string()),
                    }
                });
            },
        )
    };

    // The same callback for every row, so rows keep equal props between renders.
    let on_focus = {
        let focus = focus.clone();
        use_callback((), move |target: (usize, Option<usize>), ()| focus.set(Some(target)))
    };
    {
        // A new grid has other channels: the old focus would point at a different one.
        let focus = focus.clone();
        use_effect_with((*grid_model).clone(), move |_| focus.set(None));
    }

    // Shown by the grid while no model is loaded; the cases keep the old precedence.
    let empty_body = if grid_model.is_some() {
        html! {}
    } else if *group_index_missing {
        html! {
            <NoContent text={translate.t("MESSAGES.EPG.UPDATE_TARGET_FOR_GROUPS")} />
        }
    } else if *groups_ready && groups.is_empty() && epg_channel_filter(&search_filter).is_some() {
        html! {
            <NoContent text={translate.t("MESSAGES.EPG.NO_SEARCH_MATCHES")} />
        }
    } else if *groups_ready && groups.is_empty() {
        html! {
            <NoContent text={translate.t("MESSAGES.EPG.NO_GROUPS_WITH_EPG")} />
        }
    } else if selected_epg_source.is_some() {
        html! {}
    } else {
        html! {
            <NoContent text={translate.t("MESSAGES.EPG.SELECT_AN_EPG_TO_VIEW_CONTENT")} hint={translate.t("MESSAGES.EPG.SELECT_AN_EPG_HINT")}/>
        }
    };

    let handle_resize = {
        let set_tick = resize_tick.setter();
        let tick = *resize_tick;
        Callback::from(move |_: f64| set_tick.set(tick + 1))
    };

    // Group list of a target source; outside the scroll container, so the viewport math of the
    // grid is unaffected. Its width change only needs a viewport recompute.
    let show_groups = is_hosted_epg && !groups.is_empty();
    let group_panel = html! {
        <EpgGroupList
            title={translate.t("LABEL.EPG_GROUPS")}
            groups={(*groups).clone()}
            selected={(*selected_group).as_ref().map(|(_, name)| Arc::clone(name))}
            disabled={!*groups_ready}
            on_select={handle_select_group}
        />
    };

    // The plugin overlay: shown while a channel is focused and some plugin contributes one.
    let overlay = (*focus).and_then(|(key, programme)| {
        let has_overlay = plugin_ui.as_ref().is_some_and(|ui| ui.has_contributions(PluginSlotDto::EpgOverlay));
        let channel = (*grid_model).as_ref().and_then(|model| model.0.channels.get(key))?;
        let group = (*selected_group).as_ref().map(|(_, name)| name.to_string());
        has_overlay.then(|| overlay_context(channel, group.as_deref(), programme))
    });
    let close_overlay = {
        let focus = focus.clone();
        Callback::from(move |_: (String, MouseEvent)| focus.set(None))
    };

    html! {
        <div class="tp__epg tp__list-view">
            <PageHeader title={translate.t("LABEL.PLAYLIST_EPG")}>
                // A new source drops the text and a search still waiting to be sent.
                <Search key={*source_generation} onsearch={handle_search}/>
            </PageHeader>
            <EpgSourceSelector on_select={handle_select_source} hide_title=true
                selected={(*selected_epg_source).clone().filter(|_| !stale_target)} />
            { if stale_target {
                html! { <div class="tp__epg__main"><p role="alert">{translate.t("MESSAGES.CONFIG_CHANGED")}</p></div> }
            } else {
                html! {
                    <SplitPane
                        class="tp__epg__main"
                        first_class="tp__epg__group-panel"
                        first={group_panel}
                        second={html! {
                            <EpgGrid
                                key={format!("epg-source-{}", *source_generation)}
                                model={(*grid_model).clone()}
                                visible={(*filtered).clone()}
                                can_record={can_write_recordings && is_hosted_epg}
                                on_record={handle_record.clone()}
                                on_focus={on_focus.clone()}
                                on_end={Some(load_more.clone())}
                                resize_tick={*resize_tick}
                            >{ empty_body }</EpgGrid>
                        }}
                        first_hidden={!show_groups}
                        initial_size="14rem"
                        min_size="4.5rem"
                        max_size="24rem"
                        collapsible={true}
                        start_collapsed={is_mobile_viewport()}
                        storage_key="tp-epg-group-panel-width"
                        on_resize={handle_resize}/>
                }
            } }
            if let Some(context) = overlay {
                <div class="tp__epg__plugin-overlay" style="flex:0 0 auto;max-height:45vh;overflow:auto">
                    <IconButton name="epg_overlay_close" icon="Close" onclick={close_overlay} />
                    <PluginSlot slot={PluginSlotDto::EpgOverlay} context={Some(context)} />
                </div>
            }
        </div>
    }
}

#[cfg(test)]
mod tests {
    use super::{epg_channel_filter, overlay_context, pending_program_source_id, EpgGridModel};
    use serde_json::json;
    use shared::{
        model::{EpgChannel, EpgChannelFilter, EpgGridProgrammeDto, EpgGridRow, EpgTv, SearchRequest},
        utils::Internable,
    };

    #[test]
    fn overlay_context_carries_the_focused_channel_and_programme_without_urls() {
        let rows = vec![EpgGridRow {
            virtual_id: 42,
            name: "ZDF".intern(),
            logo: "https://logo.example/zdf.png".intern(),
            epg_channel_id: "zdf.de".intern(),
            programmes: vec![EpgGridProgrammeDto { start: 1_000, stop: 2_000, title: Some("News".intern()) }],
        }];
        let grid = EpgGridModel::from_grid_rows(&rows, |_| 0);
        let channel = &grid.channels[0];

        let with_programme = overlay_context(channel, Some("Germany"), Some(0));
        assert_eq!(
            with_programme,
            json!({
                "channel": {
                    "virtualId": 42, "name": "ZDF", "title": "ZDF", "group": "Germany",
                    "itemType": "live", "epgChannelId": "zdf.de"
                },
                "programme": {"title": "News", "start": 1000, "stop": 2000}
            })
        );
        assert!(!with_programme.to_string().contains("logo.example"), "no logo or stream URL is passed");

        let channel_only = overlay_context(channel, None, None);
        assert_eq!(channel_only["programme"], serde_json::Value::Null);
        assert_eq!(channel_only["channel"]["group"], "");
        assert_eq!(overlay_context(channel, None, Some(9))["programme"], serde_json::Value::Null);
    }

    #[test]
    fn epg_channel_filter_maps_search() {
        assert_eq!(epg_channel_filter(&SearchRequest::Clear), None);
        assert_eq!(epg_channel_filter(&SearchRequest::Text("  ".into(), None)), None);
        assert_eq!(
            epg_channel_filter(&SearchRequest::Text("zdf".into(), None)),
            Some(EpgChannelFilter::Text("zdf".into()))
        );
        assert_eq!(
            epg_channel_filter(&SearchRequest::Regexp("^ZDF".into(), None)),
            Some(EpgChannelFilter::Regexp("^ZDF".into()))
        );
    }

    #[test]
    fn pending_program_source_id_prefers_virtual_id() {
        let rows = vec![EpgGridRow {
            virtual_id: 42,
            name: "ZDF".intern(),
            logo: "".intern(),
            epg_channel_id: "123".intern(),
            programmes: vec![],
        }];
        let grid = EpgGridModel::from_grid_rows(&rows, |_| 0);
        assert_eq!(pending_program_source_id(&grid.channels[0]), "42");
    }

    #[test]
    fn pending_program_source_id_does_not_treat_numeric_epg_id_as_playlist_id() {
        let full = EpgGridModel::from_epg_tv(&EpgTv::new(vec![EpgChannel::new("123".intern())]), |_| 0);
        assert_eq!(pending_program_source_id(&full.channels[0]).len(), 0);
    }
}
