use crate::{
    app::{
        components::{
            music::{
                model::MusicReadOnlyContext,
                player::{MusicPlayerBar, MusicPlayerProvider},
                track_metadata::{metadata_edit_allowed, MusicEditProvider},
            },
            playlist::playlist_explorer::PlaylistExplorer,
            recording::target_name_for_id,
            Breadcrumbs, ErrorBoundary, MusicTab, PlaylistSourceSelector, TabItem, TabSet,
        },
        context::{ConfigContext, PlaylistExplorerContext},
    },
    hooks::{use_service_context, ServiceContext},
    i18n::use_translation,
    services::{MusicService, MusicSource},
};
use shared::model::{permission::Permission, PlaylistRequest, SourcesConfigDto, TargetOutputDto, UiPlaylistCategories};
use std::rc::Rc;
use yew::prelude::*;

/// What the playlist explorer shows for the selected request: the
/// IPTV playlist, the music catalog, or both as tabs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ExplorerTabMode {
    PlaylistOnly,
    MusicOnly,
    PlaylistAndMusic,
}

/// The tab decision of one explorer request from the live sources:
/// a target with a `subsonic` output next to a music input carries
/// music; any other output carries the playlist. Returns the mode
/// and, for a target request, the target name.
pub fn explorer_tab_mode(
    request: Option<&PlaylistRequest>,
    sources: &SourcesConfigDto,
) -> (ExplorerTabMode, Option<String>) {
    let Some(PlaylistRequest::Target(target_id)) = request else {
        return (ExplorerTabMode::PlaylistOnly, None);
    };
    let Some((target, input_names)) = sources.sources.iter().find_map(|source| {
        source.targets.iter().find(|target| target.id == *target_id).map(|target| (target, source.inputs.clone()))
    }) else {
        return (ExplorerTabMode::PlaylistOnly, None);
    };
    let has_music_output = target.output.iter().any(|output| matches!(output, TargetOutputDto::Subsonic(_)));
    let has_playlist_output = target.output.iter().any(|output| !matches!(output, TargetOutputDto::Subsonic(_)));
    let has_music_input = sources
        .inputs
        .iter()
        .filter(|input| input_names.contains(&input.name))
        .any(|input| input.input_type.is_music());
    let has_music = has_music_output && has_music_input;
    let mode = match (has_playlist_output, has_music) {
        (true, true) => ExplorerTabMode::PlaylistAndMusic,
        (false, true) => ExplorerTabMode::MusicOnly,
        _ => ExplorerTabMode::PlaylistOnly,
    };
    (mode, Some(target.name.clone()))
}

#[derive(Properties, PartialEq)]
pub struct AdminMusicViewProps {
    pub target_name: String,
}

/// Key for `AdminMusicView` bound to both the target name and the completed-load generation so
/// reloading the same target refreshes the music view while switching targets still replaces it.
pub fn admin_music_view_key(target_name: &str, load_generation: u32) -> String {
    format!("{target_name}:{load_generation}")
}

/// The read-only music catalog of one target inside the admin
/// playlist explorer. A swapped service context feeds every music
/// component the admin target source; playback runs through the
/// player bar, writes stay off.
#[component]
pub fn AdminMusicView(props: &AdminMusicViewProps) -> Html {
    let services = use_service_context();
    let target_name = props.target_name.clone();
    let can_edit = metadata_edit_allowed(
        services.auth.has_permission(Permission::LibraryRead),
        services.auth.has_permission(Permission::LibraryWrite),
    );
    let service_ctx = use_state(move || {
        let music = Rc::new(MusicService::with_source(MusicSource::AdminTarget(target_name.clone())));
        ServiceContext::from_services(Rc::new(services.with_music_service(music)))
    });
    let refresh_tick = use_state(|| 0u32);
    let on_refresh = {
        let refresh_tick = refresh_tick.clone();
        Callback::from(move |()| refresh_tick.set(*refresh_tick + 1))
    };
    html! {
        <ContextProvider<UseStateHandle<ServiceContext>> context={service_ctx}>
            <ContextProvider<MusicReadOnlyContext> context={MusicReadOnlyContext(true)}>
                <MusicPlayerProvider>
                    <MusicEditProvider can_edit={can_edit} on_refresh={on_refresh}>
                        <MusicTab key={format!("music-admin-{}", *refresh_tick)} />
                    </MusicEditProvider>
                    <MusicPlayerBar />
                </MusicPlayerProvider>
            </ContextProvider<MusicReadOnlyContext>>
        </ContextProvider<UseStateHandle<ServiceContext>>>
    }
}

#[component]
pub fn PlaylistExplorerView() -> Html {
    let translate = use_translation();
    let breadcrumbs = use_state(|| Rc::new(vec![translate.t("LABEL.PLAYLISTS"), translate.t("LABEL.EXPLORER")]));
    let playlist = use_state(|| None::<Rc<UiPlaylistCategories>>);
    let playlist_req = use_state(|| None::<PlaylistRequest>);
    let error = use_state(|| None::<String>);

    let config = use_context::<ConfigContext>().and_then(|ctx| ctx.config);
    let (tab_mode, music_target) = match (playlist_req.as_ref(), config.as_ref()) {
        (Some(request), Some(cfg)) => explorer_tab_mode(Some(request), &cfg.sources),
        _ => (ExplorerTabMode::PlaylistOnly, None),
    };
    let target_name = use_state(|| None::<String>);
    let load_generation = use_state(|| 0u32);
    let channel_order_dirty = use_mut_ref(|| false);
    let stale_target = match playlist_req.as_ref() {
        Some(PlaylistRequest::Target(id)) => {
            let current = config.as_ref().and_then(|cfg| target_name_for_id(&cfg.sources, *id, None));
            target_name.is_none() || current != *target_name
        }
        _ => false,
    };
    let current_load_generation = *load_generation;
    let context = PlaylistExplorerContext {
        playlist,
        playlist_request: playlist_req,
        error,
        target_name,
        load_generation,
        channel_order_dirty,
    };

    let playlist_body = html! { <PlaylistExplorer {stale_target} /> };
    let content = match tab_mode {
        ExplorerTabMode::MusicOnly => {
            let target = music_target.clone().unwrap_or_default();
            let music_key = admin_music_view_key(&target, current_load_generation);
            html! { <AdminMusicView key={music_key} target_name={target} /> }
        }
        ExplorerTabMode::PlaylistAndMusic => {
            let target = music_target.clone().unwrap_or_default();
            let music_key = admin_music_view_key(&target, current_load_generation);
            let tabs = Rc::new(vec![
                TabItem {
                    id: "playlist".to_string(),
                    title: translate.t("LABEL.PLAYLIST"),
                    icon: "Playlist".to_string(),
                    children: playlist_body,
                    active_class: None,
                    inactive_class: None,
                    badge: None,
                },
                TabItem {
                    id: "music".to_string(),
                    title: translate.t("LABEL.MUSIC"),
                    icon: "Music".to_string(),
                    children: html! {
                        <ErrorBoundary name={translate.t("LABEL.MUSIC")}>
                            <AdminMusicView key={music_key} target_name={target} />
                        </ErrorBoundary>
                    },
                    active_class: None,
                    inactive_class: None,
                    badge: None,
                },
            ]);
            html! { <TabSet tabs={tabs} /> }
        }
        ExplorerTabMode::PlaylistOnly => playlist_body,
    };

    html! {
        <ContextProvider<PlaylistExplorerContext> context={context}>
          <div class="tp__playlist-explorer-view tp__list-view">
            <Breadcrumbs items={&*breadcrumbs}/>
            <div class="tp__playlist-explorer-view__header">
                <h1>{ translate.t("LABEL.EXPLORER") }</h1>
            </div>
            <div class="tp__playlist-explorer-view__body tp__list-view__body">
                <div class={"tp__panel"}>
                    <PlaylistSourceSelector hide_title=true />
                    { stale_target.then(|| html! { <p role="alert">{translate.t("MESSAGES.CONFIG_CHANGED")}</p> }) }
                    <div class="tp__playlist-explorer-view__content" hidden={stale_target}>
                        { content }
                    </div>
                </div>
            </div>
        </div>
       </ContextProvider<PlaylistExplorerContext>>
    }
}

#[cfg(test)]
mod tests {
    use super::{explorer_tab_mode, ExplorerTabMode};
    use shared::model::{
        ConfigInputDto, ConfigSourceDto, ConfigTargetDto, InputType, PlaylistRequest, SourcesConfigDto,
        SubsonicTargetOutputDto, TargetOutputDto, XtreamTargetOutputDto,
    };
    use std::sync::Arc;

    fn sources() -> SourcesConfigDto {
        let input = |name: &str, input_type: InputType| ConfigInputDto {
            name: Arc::from(name),
            input_type,
            ..ConfigInputDto::default()
        };
        let target = |id: u16, name: &str, output: Vec<TargetOutputDto>| ConfigTargetDto {
            id,
            name: name.to_string(),
            output,
            ..ConfigTargetDto::default()
        };
        let subsonic = || TargetOutputDto::Subsonic(SubsonicTargetOutputDto::default());
        let xtream = || TargetOutputDto::Xtream(XtreamTargetOutputDto::default());
        SourcesConfigDto {
            inputs: vec![input("musicin", InputType::MusicLibrary), input("tv", InputType::Xtream)],
            sources: vec![
                ConfigSourceDto {
                    inputs: vec![Arc::from("musicin"), Arc::from("tv")],
                    targets: vec![
                        target(1, "musiconly", vec![subsonic()]),
                        target(2, "mixed", vec![xtream(), subsonic()]),
                        target(3, "iptv", vec![xtream()]),
                    ],
                },
                ConfigSourceDto {
                    inputs: vec![Arc::from("tv")],
                    targets: vec![target(4, "subsonic-no-music-input", vec![subsonic()])],
                },
            ],
            ..SourcesConfigDto::default()
        }
    }

    #[test]
    fn explorer_tab_decision_covers_music_only_mixed_and_iptv_only() {
        let sources = sources();
        assert_eq!(
            explorer_tab_mode(Some(&PlaylistRequest::Target(1)), &sources),
            (ExplorerTabMode::MusicOnly, Some("musiconly".to_string()))
        );
        assert_eq!(
            explorer_tab_mode(Some(&PlaylistRequest::Target(2)), &sources),
            (ExplorerTabMode::PlaylistAndMusic, Some("mixed".to_string()))
        );
        assert_eq!(
            explorer_tab_mode(Some(&PlaylistRequest::Target(3)), &sources),
            (ExplorerTabMode::PlaylistOnly, Some("iptv".to_string()))
        );
        assert_eq!(
            explorer_tab_mode(Some(&PlaylistRequest::Target(4)), &sources),
            (ExplorerTabMode::PlaylistOnly, Some("subsonic-no-music-input".to_string())),
            "a subsonic output without a music input carries no music"
        );
        assert_eq!(explorer_tab_mode(None, &sources), (ExplorerTabMode::PlaylistOnly, None));
        assert_eq!(
            explorer_tab_mode(Some(&PlaylistRequest::Input("musicin".to_string())), &sources),
            (ExplorerTabMode::PlaylistOnly, None)
        );
        assert_eq!(
            explorer_tab_mode(Some(&PlaylistRequest::Target(99)), &sources),
            (ExplorerTabMode::PlaylistOnly, None)
        );
    }

    #[test]
    fn admin_music_view_key_changes_on_reload_and_target_switch() {
        let initial = super::admin_music_view_key("music-target", 1);
        let reloaded_same = super::admin_music_view_key("music-target", 2);
        let other_target = super::admin_music_view_key("other-target", 2);

        assert_ne!(initial, reloaded_same, "reloading the same target must produce a fresh key");
        assert_ne!(reloaded_same, other_target, "switching targets must produce a distinct key");
    }
}
