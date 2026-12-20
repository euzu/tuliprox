use super::{
    now_playing::NowPlaying,
    provider::{use_music_player_context, use_player_events},
    queue_list::QueueList,
    transport::{SeekBar, TransportButtons, VolumeControl},
};
use crate::{
    app::components::{
        music::model::{generated_cover, use_music_read_only},
        AppIcon, IconButton, ImageButton,
    },
    hooks::use_service_context,
    i18n::use_translation,
    services::cover_url_with_size,
};
use shared::model::MusicTrackDto;
use std::rc::Rc;
use wasm_bindgen::JsCast;
use web_sys::{window, HtmlElement, MouseEvent};
use yew::prelude::*;

/// Sticky bottom bar of the music tab: cover, title, transport
/// controls, seek and volume sliders, the queue panel and the star
/// of the current track. The cover and the expand button open the
/// now playing view. On narrow screens only the cover, the title,
/// play and pause, next, and expand stay visible. The bar height
/// is published as a CSS variable so page content can pad by it.
#[component]
pub fn MusicPlayerBar() -> Html {
    let translate = use_translation();
    let context = use_music_player_context();
    let engine = context.engine();
    let version = use_player_events(Rc::clone(&engine));
    let snapshot = engine.snapshot();
    let services = use_service_context();
    {
        let toastr = Rc::clone(&services.toastr);
        let translate = translate.clone();
        let notice = snapshot.queue_limit_notice;
        use_effect_with(notice, move |notice| {
            if *notice != 0 {
                toastr.error(translate.t("LABEL.MUSIC_QUEUE_LIMIT"));
            }
            || ()
        });
    }
    let queue_open = use_state(|| false);
    let read_only = use_music_read_only();
    let bar_ref = use_node_ref();
    let _render_version = *version;

    let track_id = match (&snapshot.live, &snapshot.current_track) {
        (Some(station), _) => format!("radio:{}", station.id),
        (None, Some(track)) => track.id.clone(),
        (None, None) => String::new(),
    };
    {
        let bar_ref = bar_ref.clone();
        use_effect_with((track_id.clone(), *queue_open), move |(has_track, _)| {
            let root = window()
                .and_then(|win| win.document())
                .and_then(|doc| doc.document_element())
                .and_then(|element| element.dyn_into::<HtmlElement>().ok());
            if let (Some(root), Some(element)) = (&root, bar_ref.cast::<HtmlElement>()) {
                if !has_track.is_empty() {
                    let height = element.offset_height();
                    let _ = root.style().set_property("--music-player-bar-height", &format!("{height}px"));
                }
            }
            move || {
                if let Some(root) = window()
                    .and_then(|win| win.document())
                    .and_then(|doc| doc.document_element())
                    .and_then(|element| element.dyn_into::<HtmlElement>().ok())
                {
                    let _ = root.style().remove_property("--music-player-bar-height");
                }
            }
        });
    }

    // Memoized so the now playing props stay equal across bar
    // re-renders and the view does not render twice per tick.
    // The hook runs above the no-track return, so every render
    // calls the same hooks in the same order.
    let close_context = context.clone();
    let close_now_playing = use_callback((), move |(), ()| close_context.set_now_playing_open(false));

    if let Some(station) = snapshot.live.clone() {
        let title = super::live::live_title(&station);
        return html! {
            <div ref={bar_ref} class="tp__music-player-bar tp__music-player-bar--live" role="region" aria-label={translate.t("LABEL.MUSIC_PLAYER")}>
                <div class="tp__music-player-bar__main">
                    <div class="tp__music-player-bar__identity">
                        { station_cover(&station) }
                        <div class="tp__music-player-bar__track" aria-live="polite" aria-atomic="true">
                            <span class="tp__music-player-bar__title">{ title }</span>
                            <span class="tp__music-player-bar__artist">{ &station.name }</span>
                        </div>
                    </div>
                    <TransportButtons engine={engine.clone()} playing={snapshot.playing} shuffle={snapshot.shuffle} live=true class="tp__music-player-bar__controls" />
                    <SeekBar engine={engine.clone()} position_secs={snapshot.position_secs} duration_secs={0.0} aria_value_text={String::new()} live=true class="tp__music-player-bar__optional" />
                    <div class="tp__music-player-bar__actions">
                        <span class="tp__music-player-bar__optional tp__music-player-bar__volume-wrap">
                            <VolumeControl engine={engine.clone()} volume={snapshot.volume} muted={snapshot.muted} />
                        </span>
                    </div>
                </div>
            </div>
        };
    }

    let Some(track) = snapshot.current_track.clone() else {
        return html! {};
    };
    let duration = snapshot.effective_duration_secs();

    let toggle_star = {
        let engine = engine.clone();
        Callback::from(move |_: (String, MouseEvent)| engine.toggle_star_current())
    };
    let toggle_queue = {
        let queue_open = queue_open.clone();
        Callback::from(move |_: (String, MouseEvent)| queue_open.set(!*queue_open))
    };
    let open_now_playing = {
        let context = context.clone();
        Callback::from(move |_| context.set_now_playing_open(true))
    };
    let open_now_playing_button = {
        let context = context.clone();
        Callback::from(move |_: (String, MouseEvent)| context.set_now_playing_open(true))
    };
    let open_label = translate.t("LABEL.MUSIC_OPEN_NOW_PLAYING");
    let star_label = translate.t(if track.starred { "LABEL.MUSIC_UNSTAR" } else { "LABEL.MUSIC_STAR" });
    let artist = track.artist.clone().unwrap_or_default();
    let album = track.album.clone().unwrap_or_default();
    let subtitle = if artist.is_empty() {
        album
    } else if album.is_empty() {
        artist
    } else {
        format!("{artist} - {album}")
    };

    let nav = context.nav_callbacks();
    let now_playing = if context.now_playing_open() {
        html! {
            <NowPlaying
                on_close={close_now_playing}
                on_open_album={nav.as_ref().map(|nav| nav.open_album.clone())}
                on_open_artist={nav.as_ref().map(|nav| nav.open_artist.clone())}
            />
        }
    } else {
        html! {}
    };

    html! {
        <>
            <div ref={bar_ref} class="tp__music-player-bar" role="region" aria-label={translate.t("LABEL.MUSIC_PLAYER")}>
                if *queue_open {
                    <QueueList engine={engine.clone()} rows={snapshot.queue_rows.clone()} queue_offset={snapshot.queue_offset} queue_total={snapshot.queue_total} current_index={snapshot.current_index} show_clear=true class="tp__music-player-bar__queue" />
                }
                <div class="tp__music-player-bar__main">
                    <div class="tp__music-player-bar__identity">
                        <ImageButton
                            class="tp__music-player-bar__cover-button"
                            aria_label={Some(open_label.clone())}
                            title={Some(open_label.clone())}
                            onclick={open_now_playing}
                        >
                            { cover_image(&track) }
                        </ImageButton>
                        <div class="tp__music-player-bar__track" aria-live="polite" aria-atomic="true">
                            <span class="tp__music-player-bar__title">{ &track.title }</span>
                            <span class="tp__music-player-bar__artist">{ subtitle }</span>
                        </div>
                    </div>
                    <TransportButtons engine={engine.clone()} playing={snapshot.playing} shuffle={snapshot.shuffle} class="tp__music-player-bar__controls" />
                    <SeekBar engine={engine.clone()} position_secs={snapshot.position_secs} duration_secs={duration} aria_value_text={snapshot.seek_aria_value_text()} class="tp__music-player-bar__optional" />
                    <div class="tp__music-player-bar__actions">
                        if !read_only {
                            <span class="tp__music-player-bar__optional">
                                <IconButton name="music-star" icon={if track.starred { "Star" } else { "StarOutline" }} class={if track.starred { "active" } else { "" }} hint={star_label.clone()} aria_label={star_label} onclick={toggle_star} />
                            </span>
                        }
                        <span class="tp__music-player-bar__optional tp__music-player-bar__volume-wrap">
                            <VolumeControl engine={engine.clone()} volume={snapshot.volume} muted={snapshot.muted} />
                        </span>
                        <IconButton name="music-expand" icon="Expand" hint={open_label.clone()} aria_label={open_label} aria_expanded={Some(context.now_playing_open())} onclick={open_now_playing_button} />
                        <span class="tp__music-player-bar__optional">
                            <IconButton name="music-queue" icon="Playlist" class={if *queue_open { "active" } else { "" }} hint={translate.t("LABEL.MUSIC_QUEUE")} aria_label={translate.t("LABEL.MUSIC_QUEUE")} aria_expanded={Some(*queue_open)} onclick={toggle_queue} />
                        </span>
                    </div>
                </div>
            </div>
            { now_playing }
        </>
    }
}

fn station_cover(station: &super::live::LiveStation) -> Html {
    match station.logo.as_deref().filter(|logo| !logo.is_empty()) {
        Some(logo) => html! {
            <img class="tp__music-player-bar__cover" src={logo.to_string()} alt="" />
        },
        None => html! {
            <span class="tp__music-player-bar__cover tp__music-player-bar__cover--station" aria-hidden="true">
                { super::live::station_initials(&station.name) }
            </span>
        },
    }
}

fn cover_image(track: &MusicTrackDto) -> Html {
    if let Some(cover_url) = track.cover_url.as_deref().filter(|url| !url.is_empty()) {
        html! {
            <img class="tp__music-player-bar__cover" src={cover_url_with_size(cover_url, 128)} alt="" />
        }
    } else {
        let cover = generated_cover(&track.id, &track.title);
        html! {
            <span
                class="tp__music-player-bar__cover tp__music-player-bar__cover--generated"
                style={format!("--generated-hue: {}", cover.hue)}
                aria-hidden="true"
            >
                <span class="tp__music-player-bar__generated-initials">{ cover.initials }</span>
                <AppIcon name="Music" />
            </span>
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::engine::PlayerEvent;
    use std::rc::Rc;
    use yew::Callback;

    #[test]
    fn the_close_callback_hook_runs_before_the_no_track_return() {
        // Yew hooks must run in the same order on every render:
        // the memoized close callback sits above the early
        // return, so starting playback from an empty queue (or
        // clearing one) never changes the hook count.
        let source = include_str!("bar.rs");
        let hook = source.find("use_callback((),");
        let early = source.find("let Some(track) = snapshot.current_track.clone()");
        assert!(
            matches!((hook, early), (Some(hook_at), Some(return_at)) if hook_at < return_at),
            "use_callback must precede the no-track early return"
        );
    }

    #[test]
    fn player_events_keep_distinct_names_for_subscribers() {
        // The bar subscribes to every event kind, so the enum values
        // must stay distinct for the render counter to work.
        let events =
            [PlayerEvent::Track, PlayerEvent::Playback, PlayerEvent::Queue, PlayerEvent::Position, PlayerEvent::Volume];
        assert_eq!(events.len(), 5);
        let mut seen = std::collections::HashSet::new();
        for event in events {
            assert!(seen.insert(format!("{event:?}")));
        }
        let counter = Rc::new(std::cell::Cell::new(0i64));
        let captured = counter.clone();
        let callback = Callback::from(move |_: PlayerEvent| captured.set(captured.get() + 1));
        for event in events {
            callback.emit(event);
        }
        assert_eq!(counter.get(), 5);
    }
}
