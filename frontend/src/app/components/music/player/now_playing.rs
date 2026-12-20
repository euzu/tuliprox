use super::{
    accent::{apply_accent, load_accent_color, page_is_dark},
    lyrics::{clamped_scroll_target, lyric_seek_secs, should_autoscroll, synced_line_index, ProgrammaticScroll},
    provider::{use_music_player, use_player_events},
    queue_list::QueueList,
    transport::{SeekBar, TransportButtons, VolumeControl},
};
use crate::{
    app::components::{CustomDialog, IconButton, ImageButton, TextButton},
    hooks::use_service_context,
    i18n::use_translation,
    services::cover_url_with_size,
};
use shared::model::{MusicLyricsDto, MusicTrackDto};
use std::rc::Rc;
use wasm_bindgen::JsCast;
use web_sys::{Event as ScrollEvent, HtmlElement, MouseEvent};
use yew::{platform::spawn_local, prelude::*};

/// One tab of the now playing view.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum NowPlayingTab {
    NowPlaying,
    Lyrics,
    UpNext,
    Info,
}

impl NowPlayingTab {
    const ALL: [Self; 4] = [Self::NowPlaying, Self::Lyrics, Self::UpNext, Self::Info];

    const fn label_key(self) -> &'static str {
        match self {
            Self::NowPlaying => "LABEL.MUSIC_NOW_PLAYING",
            Self::Lyrics => "LABEL.MUSIC_LYRICS",
            Self::UpNext => "LABEL.MUSIC_UP_NEXT",
            Self::Info => "LABEL.MUSIC_INFO",
        }
    }
}

/// The full now playing view: a modal drawer over the player bar
/// with the large cover, shared transport controls, and tabs for
/// the track summary, synced lyrics, the draggable queue, and
/// technical info. The dialog traps focus while open and returns
/// it to the opener on close.
#[derive(Properties, PartialEq)]
pub struct NowPlayingProps {
    pub on_close: Callback<()>,
    #[prop_or_default]
    pub on_open_album: Option<Callback<(String, String)>>,
    #[prop_or_default]
    pub on_open_artist: Option<Callback<(String, String)>>,
}

#[component]
pub fn NowPlaying(props: &NowPlayingProps) -> Html {
    let translate = use_translation();
    let services = use_service_context();
    let engine = use_music_player();
    let version = use_player_events(Rc::clone(&engine));
    let _render_version = *version;
    let snapshot = engine.snapshot();
    let track = snapshot.current_track.clone();
    let read_only = super::super::model::use_music_read_only();

    let tab = use_state(|| NowPlayingTab::NowPlaying);
    let lyrics = use_state(|| None::<Rc<MusicLyricsDto>>);
    let lyrics_for = use_state(String::new);
    let panel_ref = use_node_ref();
    let lyrics_ref = use_node_ref();
    let last_scroll_ms = use_mut_ref(|| None::<i64>);
    // Generation of the current lyrics fetch: a late answer of
    // an older track must not overwrite the newer track state.
    let lyrics_generation = use_mut_ref(|| 0u64);
    // The auto-scroll currently in flight, so the scroll
    // events it triggers do not count as manual scrolls.
    let programmatic_scroll = use_mut_ref(|| None::<ProgrammaticScroll>);

    let track_id = track.as_ref().map_or_else(String::new, |track| track.id.clone());
    {
        let music = Rc::clone(&services.music);
        let lyrics = lyrics.clone();
        let lyrics_for = lyrics_for.clone();
        let lyrics_generation = lyrics_generation.clone();
        use_effect_with(track_id.clone(), move |track_id| {
            let generation = {
                let mut counter = lyrics_generation.borrow_mut();
                *counter = counter.wrapping_add(1);
                *counter
            };
            if track_id.is_empty() {
                lyrics.set(None);
                lyrics_for.set(String::new());
                return Box::new(|| ()) as Box<dyn FnOnce()>;
            }
            let music = music.clone();
            let lyrics = lyrics.clone();
            let lyrics_for = lyrics_for.clone();
            let lyrics_generation = lyrics_generation.clone();
            let cleanup_generation = lyrics_generation.clone();
            let track_id = track_id.clone();
            spawn_local(async move {
                let fetched = music.get_lyrics(&track_id).await.ok().flatten();
                if *lyrics_generation.borrow() != generation {
                    return;
                }
                lyrics.set(fetched);
                lyrics_for.set(track_id);
            });
            Box::new(move || {
                let mut counter = cleanup_generation.borrow_mut();
                *counter = counter.wrapping_add(1);
            }) as Box<dyn FnOnce()>
        });
    }

    let cover_url = track.as_ref().and_then(|track| track.cover_url.clone());
    {
        let panel_ref = panel_ref.clone();
        use_effect_with(cover_url.clone(), move |cover_url| {
            let apply = |rgb| {
                if let Some(element) = panel_ref.cast::<HtmlElement>() {
                    apply_accent(&element, rgb);
                }
            };
            match cover_url.as_deref().filter(|url| !url.is_empty()) {
                Some(url) => {
                    let sampled = cover_url_with_size(url, 128);
                    let panel_ref = panel_ref.clone();
                    load_accent_color(
                        &sampled,
                        page_is_dark(),
                        Rc::new(move |rgb| {
                            if let Some(element) = panel_ref.cast::<HtmlElement>() {
                                apply_accent(&element, rgb);
                            }
                        }),
                    );
                }
                None => apply(None),
            }
            || ()
        });
    }

    let on_close = {
        let on_close = props.on_close.clone();
        Callback::from(move |_: (String, MouseEvent)| on_close.emit(()))
    };

    let header = html! {
        <div class="tp__music-now-playing__header">
            <span class="tp__music-now-playing__header-title">{ translate.t("LABEL.MUSIC_NOW_PLAYING") }</span>
            <IconButton name="music-now-playing-close" icon="Close" hint={translate.t("LABEL.CLOSE")} aria_label={translate.t("LABEL.CLOSE")} onclick={on_close} />
        </div>
    };

    // Lyrics position reads run before the empty-track early
    // return below, so every hook runs on every render.
    let position_ms = (snapshot.position_secs * 1000.0) as i64;
    let loaded_lyrics = track.as_ref().and_then(|track| (*lyrics_for == track.id).then(|| (*lyrics).clone()).flatten());
    let active_line = loaded_lyrics
        .as_ref()
        .and_then(|dto| dto.synced.then(|| synced_line_index(&dto.lines, position_ms, dto.offset_ms)).flatten());

    {
        let lyrics_ref = lyrics_ref.clone();
        let last_scroll_ms = last_scroll_ms.clone();
        let programmatic_scroll = programmatic_scroll.clone();
        use_effect_with((active_line, *tab, track_id.clone()), move |(active, tab, _)| {
            if *tab != NowPlayingTab::Lyrics {
                return Box::new(|| ()) as Box<dyn FnOnce()>;
            }
            let Some(active) = *active else { return Box::new(|| ()) as Box<dyn FnOnce()> };
            if !should_autoscroll(*last_scroll_ms.borrow(), js_sys::Date::now() as i64) {
                return Box::new(|| ()) as Box<dyn FnOnce()>;
            }
            if let Some(container) = lyrics_ref.cast::<HtmlElement>() {
                if let Ok(nodes) = container.query_selector_all(".tp__music-now-playing__lyric-line--synced") {
                    if let Some(node) = nodes.item(active as u32) {
                        if let Ok(line) = node.dyn_into::<HtmlElement>() {
                            let target = line.offset_top() - container.client_height() / 2 + line.client_height() / 2;
                            let max_offset = container.scroll_height() - container.client_height();
                            let target = clamped_scroll_target(target, max_offset);
                            *programmatic_scroll.borrow_mut() = Some(ProgrammaticScroll::new(
                                target,
                                container.scroll_top(),
                                js_sys::Date::now() as i64,
                            ));
                            container.set_scroll_top(target);
                        }
                    }
                }
            }
            Box::new(|| ()) as Box<dyn FnOnce()>
        });
    }

    let Some(track) = track else {
        return html! {
            <CustomDialog open=true modal=true close_on_backdrop_click=true class="tp__music-now-playing-dialog" aria_label={Some(translate.t("LABEL.MUSIC_NOW_PLAYING"))} on_close={Some(props.on_close.clone())}>
                <div class="tp__music-now-playing" ref={panel_ref}>
                    { header }
                    <p class="tp__music-now-playing__hint">{ translate.t("LABEL.MUSIC_QUEUE_EMPTY") }</p>
                </div>
            </CustomDialog>
        };
    };

    let duration = snapshot.effective_duration_secs();

    let on_lyrics_scroll = {
        let last_scroll_ms = last_scroll_ms.clone();
        let programmatic_scroll = programmatic_scroll.clone();
        Callback::from(move |event: ScrollEvent| {
            // Scroll events of the auto-scroll itself - its
            // smooth intermediate offsets and its clamped
            // landing offset - count as programmatic while it
            // is in flight and start no suppression window. A
            // scroll outside that flight is a manual scroll.
            let now_ms = js_sys::Date::now() as i64;
            let scrolled_top =
                event.target().and_then(|target| target.dyn_into::<HtmlElement>().ok()).map(|el| el.scroll_top());
            if let Some(top) = scrolled_top {
                let mut pending = programmatic_scroll.borrow_mut();
                if let Some(tracker) = pending.as_mut() {
                    if tracker.on_scroll(top, now_ms) {
                        return;
                    }
                    *pending = None;
                }
            }
            *last_scroll_ms.borrow_mut() = Some(now_ms);
        })
    };

    let tabs = html! {
        <div class="tp__music-now-playing__tabs" role="tablist" aria-label={translate.t("LABEL.MUSIC_NOW_PLAYING")}>
            { for NowPlayingTab::ALL.iter().map(|tab_value| {
                let tab_state = tab.clone();
                let value = *tab_value;
                html! {
                    <ImageButton
                        key={value.label_key()}
                        class={if *tab == value {
                            "tp__music-now-playing__tab tp__music-now-playing__tab--active".to_string()
                        } else {
                            "tp__music-now-playing__tab".to_string()
                        }}
                        role={Some("tab".to_string())}
                        aria_selected={Some(*tab == value)}
                        aria_controls={Some(format!("music-now-playing-panel-{}", value.label_key()))}
                        onclick={Callback::from(move |_| tab_state.set(value))}
                    >
                        { Html::from(translate.t(value.label_key())) }
                    </ImageButton>
                }
            }) }
        </div>
    };

    let artist_link = track_link(&track, true, props);
    let album_link = track_link(&track, false, props);
    let star_label = translate.t(if track.starred { "LABEL.MUSIC_UNSTAR" } else { "LABEL.MUSIC_STAR" });
    let toggle_star = {
        let engine = engine.clone();
        Callback::from(move |_: (String, MouseEvent)| engine.toggle_star_current())
    };

    let panel_id = format!("music-now-playing-panel-{}", tab.label_key());
    let body = match *tab {
        NowPlayingTab::NowPlaying => {
            let meta = track_meta_line(&track, &translate.t("LABEL.MUSIC_BROWSE_TRACK_COUNT"));
            html! {
                <div class="tp__music-now-playing__panel" role="tabpanel" id={panel_id} aria-label={translate.t("LABEL.MUSIC_NOW_PLAYING")}>
                    <super::super::cards::CoverImage cover_url={track.cover_url.clone()} size={super::super::model::COVER_SIZE_LARGE} class="tp__music-now-playing__cover" generated_id={track.id.clone()} generated_name={track.title.clone()} />
                    <h2 class="tp__music-now-playing__title" title={track.title.clone()}>{ &track.title }</h2>
                    <div class="tp__music-now-playing__links">{ artist_link }{ album_link }</div>
                    if !meta.is_empty() { <p class="tp__music-now-playing__meta">{ meta }</p> }
                    <SeekBar engine={engine.clone()} position_secs={snapshot.position_secs} duration_secs={duration} aria_value_text={snapshot.seek_aria_value_text()} live={snapshot.live.is_some()} class="tp__music-now-playing__seek" />
                    <div class="tp__music-now-playing__controls-row">
                        <TransportButtons engine={engine.clone()} playing={snapshot.playing} shuffle={snapshot.shuffle} live={snapshot.live.is_some()} />
                        if !read_only {
                            <IconButton name="music-now-playing-star" icon={if track.starred { "Star" } else { "StarOutline" }} class={if track.starred { "active" } else { "" }} hint={star_label.clone()} aria_label={star_label} onclick={toggle_star} />
                        }
                        <span class="tp__music-now-playing__volume-wrap">
                            <VolumeControl engine={engine.clone()} volume={snapshot.volume} muted={snapshot.muted} />
                        </span>
                    </div>
                </div>
            }
        }
        NowPlayingTab::Lyrics => {
            let content = lyrics_panel(
                loaded_lyrics.as_deref(),
                *lyrics_for != track.id,
                active_line,
                &engine,
                &translate.t("LABEL.MUSIC_LYRICS_EMPTY"),
                &translate.t("LABEL.MUSIC_LOADING"),
            );
            html! {
                <div class="tp__music-now-playing__panel tp__music-now-playing__panel--lyrics" role="tabpanel" id={panel_id} aria-label={translate.t("LABEL.MUSIC_LYRICS")}>
                    <div class="tp__music-now-playing__lyrics" ref={lyrics_ref} onscroll={on_lyrics_scroll} tabindex="0" aria-label={translate.t("LABEL.MUSIC_LYRICS")}>
                        { content }
                    </div>
                </div>
            }
        }
        NowPlayingTab::UpNext => html! {
            <div class="tp__music-now-playing__panel" role="tabpanel" id={panel_id} aria-label={translate.t("LABEL.MUSIC_UP_NEXT")}>
                <QueueList engine={engine.clone()} rows={snapshot.queue_rows.clone()} queue_offset={snapshot.queue_offset} queue_total={snapshot.queue_total} current_index={snapshot.current_index} show_clear=true />
            </div>
        },
        NowPlayingTab::Info => html! {
            <div class="tp__music-now-playing__panel" role="tabpanel" id={panel_id} aria-label={translate.t("LABEL.MUSIC_INFO")}>
                { info_panel(&track, &translate) }
            </div>
        },
    };

    html! {
        <CustomDialog open=true modal=true close_on_backdrop_click=true class="tp__music-now-playing-dialog" aria_label={Some(translate.t("LABEL.MUSIC_NOW_PLAYING"))} on_close={Some(props.on_close.clone())}>
            <div class="tp__music-now-playing" ref={panel_ref}>
                { header }
                { tabs }
                { body }
            </div>
        </CustomDialog>
    }
}

fn track_link(track: &MusicTrackDto, artist: bool, props: &NowPlayingProps) -> Html {
    let (id, name, callback) = if artist {
        (&track.artist_id, track.artist.clone(), props.on_open_artist.clone())
    } else {
        (&track.album_id, track.album.clone(), props.on_open_album.clone())
    };
    let Some(name) = name.filter(|name| !name.is_empty()) else { return html! {} };
    let (Some(id), Some(callback)) = (id, callback) else {
        return html! { <span class="tp__music-now-playing__link-text">{ name }</span> };
    };
    let target = (id.clone(), name.clone());
    let on_close = props.on_close.clone();
    html! {
        <TextButton
            name={if artist { "now-playing-artist" } else { "now-playing-album" }}
            class="tertiary tp__music-now-playing__link"
            title={name}
            onclick={Callback::from(move |_: String| {
                callback.emit(target.clone());
                on_close.emit(());
            })}
        />
    }
}

fn track_meta_line(track: &MusicTrackDto, _track_count_label: &str) -> String {
    let mut parts: Vec<String> = Vec::new();
    if let Some(year) = track.year {
        parts.push(year.to_string());
    }
    if let Some(genre) = track.genre.clone().filter(|genre| !genre.is_empty()) {
        parts.push(genre);
    }
    parts.join(" - ")
}

fn lyrics_panel(
    loaded: Option<&MusicLyricsDto>,
    loading: bool,
    active_line: Option<usize>,
    engine: &Rc<super::engine::MusicPlayerEngine>,
    empty_label: &str,
    loading_label: &str,
) -> Html {
    if loading {
        return html! { <p class="tp__music-now-playing__hint">{ loading_label.to_string() }</p> };
    }
    let Some(dto) = loaded else {
        return html! { <p class="tp__music-now-playing__hint">{ empty_label.to_string() }</p> };
    };
    if dto.lines.is_empty() {
        return html! { <p class="tp__music-now-playing__hint">{ empty_label.to_string() }</p> };
    }
    if !dto.synced {
        return html! {
            <div class="tp__music-now-playing__lyrics-plain">
                { for dto.lines.iter().enumerate().map(|(index, line)| {
                    let text = if line.value.is_empty() { " ".to_string() } else { line.value.clone() };
                    html! { <p key={format!("plain-{index}")}>{ text }</p> }
                }) }
            </div>
        };
    }
    let offset_ms = dto.offset_ms;
    html! {
        <div class="tp__music-now-playing__lyrics-synced">
            { for dto.lines.iter().enumerate().map(|(index, line)| {
                let engine = engine.clone();
                let start_ms = line.start_ms;
                let text = if line.value.is_empty() { " ".to_string() } else { line.value.clone() };
                let is_active = active_line == Some(index);
                html! {
                    <TextButton
                        name={format!("lyric-line-{index}")}
                        class={format!("tertiary tp__music-now-playing__lyric-line tp__music-now-playing__lyric-line--synced{}", if is_active { " tp__music-now-playing__lyric-line--active" } else { "" })}
                        title={text.clone()}
                        aria_label={Some(text)}
                        aria_pressed={is_active.then_some("true")}
                        onclick={Callback::from(move |_: String| {
                            if let Some(secs) = lyric_seek_secs(start_ms, offset_ms) {
                                engine.seek_to(secs);
                            }
                        })}
                    />
                }
            }) }
        </div>
    }
}

fn info_panel(track: &MusicTrackDto, translate: &crate::i18n::YewI18n) -> Html {
    let mut rows: Vec<(String, String)> = Vec::new();
    if let Some(suffix) = track.suffix.clone().filter(|suffix| !suffix.is_empty()) {
        rows.push((translate.t("LABEL.MUSIC_INFO_FORMAT"), suffix));
    }
    if let Some(bitrate) = track.bitrate {
        rows.push((
            translate.t("LABEL.MUSIC_INFO_BITRATE"),
            translate.t("LABEL.MUSIC_INFO_BITRATE_VALUE").replace("{value}", &bitrate.to_string()),
        ));
    }
    let duration = super::super::model::format_duration_secs(track.duration_secs);
    if !duration.is_empty() {
        rows.push((translate.t("LABEL.MUSIC_INFO_DURATION"), duration));
    }
    if let Some(year) = track.year {
        rows.push((translate.t("LABEL.MUSIC_INFO_YEAR"), year.to_string()));
    }
    if let Some(genre) = track.genre.clone().filter(|genre| !genre.is_empty()) {
        rows.push((translate.t("LABEL.MUSIC_INFO_GENRE"), genre));
    }
    rows.push((translate.t("LABEL.MUSIC_INFO_PLAYS"), track.play_count.to_string()));
    html! {
        <dl class="tp__music-now-playing__info">
            { for rows.into_iter().map(|(label, value)| html! {
                <div class="tp__music-now-playing__info-row" key={label.clone()}>
                    <dt class="tp__music-now-playing__info-label">{ label }</dt>
                    <dd class="tp__music-now-playing__info-value">{ value }</dd>
                </div>
            }) }
        </dl>
    }
}
