use super::{
    provider::{use_music_player, use_player_events},
    queue::format_track_time,
};
use crate::{
    app::components::{AppIcon, IconButton, NumericRangeSlider, TextButton},
    i18n::use_translation,
    services::cover_url_with_size,
};
use shared::model::MusicTrackDto;
use std::rc::Rc;
use yew::prelude::*;

/// Sticky bottom bar of the music tab: cover, title, transport
/// controls, seek and volume sliders, the queue panel and the star
/// of the current track. On narrow screens only the cover, the
/// title, play and pause, and next stay visible.
#[component]
pub fn MusicPlayerBar() -> Html {
    let translate = use_translation();
    let engine = use_music_player();
    let version = use_player_events(Rc::clone(&engine));
    let snapshot = engine.snapshot();
    let queue_open = use_state(|| false);
    let _render_version = *version;

    let Some(track) = snapshot.current_track.clone() else {
        return html! {};
    };
    let duration = snapshot.effective_duration_secs();

    let previous = {
        let engine = engine.clone();
        Callback::from(move |_: (String, MouseEvent)| engine.previous())
    };
    let toggle_play = {
        let engine = engine.clone();
        Callback::from(move |_: (String, MouseEvent)| engine.toggle_play_pause())
    };
    let next = {
        let engine = engine.clone();
        Callback::from(move |_: (String, MouseEvent)| engine.next())
    };
    let toggle_mute = {
        let engine = engine.clone();
        Callback::from(move |_: (String, MouseEvent)| engine.toggle_mute())
    };
    let toggle_star = {
        let engine = engine.clone();
        Callback::from(move |_: (String, MouseEvent)| engine.toggle_star_current())
    };
    let toggle_shuffle = {
        let engine = engine.clone();
        let shuffle = snapshot.shuffle;
        Callback::from(move |_: (String, MouseEvent)| engine.set_shuffle(!shuffle))
    };
    let toggle_queue = {
        let queue_open = queue_open.clone();
        Callback::from(move |_: (String, MouseEvent)| queue_open.set(!*queue_open))
    };
    let seek = {
        let engine = engine.clone();
        Callback::from(move |value: f64| engine.seek_to(value))
    };
    let seek_preview = {
        let engine = engine.clone();
        Callback::from(move |value: f64| engine.preview_position(value))
    };
    let volume = {
        let engine = engine.clone();
        Callback::from(move |value: f64| engine.set_volume(value / 100.0))
    };

    let play_label = translate.t(if snapshot.playing { "LABEL.MUSIC_PAUSE" } else { "LABEL.MUSIC_PLAY" });
    let mute_label = translate.t(if snapshot.muted { "LABEL.MUSIC_UNMUTE" } else { "LABEL.MUSIC_MUTE" });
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

    html! {
        <div class="tp__music-player-bar" role="region" aria-label={translate.t("LABEL.MUSIC_PLAYER")} aria-live="off">
            if *queue_open {
                { queue_panel(&snapshot.queue, snapshot.current_index, &translate.t("LABEL.MUSIC_QUEUE"), &translate.t("LABEL.MUSIC_QUEUE_EMPTY"), &translate.t("LABEL.MUSIC_MOVE_UP"), &translate.t("LABEL.MUSIC_MOVE_DOWN"), &engine) }
            }
            <div class="tp__music-player-bar__main">
                <div class="tp__music-player-bar__identity">
                    { cover_image(&track) }
                    <div class="tp__music-player-bar__track">
                        <span class="tp__music-player-bar__title">{ &track.title }</span>
                        <span class="tp__music-player-bar__artist">{ subtitle }</span>
                    </div>
                </div>
                <div class="tp__music-player-bar__controls">
                    <span class="tp__music-player-bar__optional">
                        <IconButton name="music-previous" icon="SkipPrevious" hint={translate.t("LABEL.MUSIC_PREVIOUS_TRACK")} aria_label={translate.t("LABEL.MUSIC_PREVIOUS_TRACK")} onclick={previous} />
                    </span>
                    <IconButton name="music-play-pause" icon={if snapshot.playing { "Pause" } else { "Play" }} hint={play_label.clone()} aria_label={play_label} onclick={toggle_play} />
                    <IconButton name="music-next" icon="SkipNext" hint={translate.t("LABEL.MUSIC_NEXT_TRACK")} aria_label={translate.t("LABEL.MUSIC_NEXT_TRACK")} onclick={next} />
                    <span class="tp__music-player-bar__optional">
                        <IconButton name="music-shuffle" icon="Shuffle" class={if snapshot.shuffle { "active" } else { "" }} hint={translate.t("LABEL.MUSIC_SHUFFLE")} aria_label={translate.t("LABEL.MUSIC_SHUFFLE")} onclick={toggle_shuffle} />
                    </span>
                </div>
                <div class="tp__music-player-bar__seek tp__music-player-bar__optional">
                    <span class="tp__music-player-bar__time">{ format_track_time(snapshot.position_secs) }</span>
                    <span class="tp__music-player-bar__seek-slider">
                        <NumericRangeSlider
                            name="music-seek"
                            value={snapshot.position_secs}
                            min={0.0}
                            max={duration.max(1.0)}
                            integer={true}
                            disabled={duration <= 0.0}
                            aria_label={translate.t("LABEL.MUSIC_SEEK")}
                            aria_valuetext={snapshot.seek_aria_value_text()}
                            on_change={seek}
                            on_input={Some(seek_preview)}
                        />
                    </span>
                    <span class="tp__music-player-bar__time">{ format_track_time(duration) }</span>
                </div>
                <div class="tp__music-player-bar__actions">
                    <span class="tp__music-player-bar__optional">
                        <IconButton name="music-star" icon={if track.starred { "Star" } else { "StarOutline" }} class={if track.starred { "active" } else { "" }} hint={star_label.clone()} aria_label={star_label} onclick={toggle_star} />
                    </span>
                    <span class="tp__music-player-bar__optional tp__music-player-bar__volume-wrap">
                        <IconButton name="music-mute" icon={if snapshot.muted || snapshot.volume == 0.0 { "VolumeOff" } else { "Volume" }} hint={mute_label.clone()} aria_label={mute_label} onclick={toggle_mute} />
                        <span class="tp__music-player-bar__volume-slider">
                            <NumericRangeSlider
                                name="music-volume"
                                value={(snapshot.volume * 100.0).round()}
                                min={0.0}
                                max={100.0}
                                integer={true}
                                aria_label={translate.t("LABEL.MUSIC_VOLUME")}
                                aria_valuetext={format!("{:.0}%", snapshot.volume * 100.0)}
                                on_change={volume}
                            />
                        </span>
                    </span>
                    <span class="tp__music-player-bar__optional">
                        <IconButton name="music-queue" icon="Playlist" class={if *queue_open { "active" } else { "" }} hint={translate.t("LABEL.MUSIC_QUEUE")} aria_label={translate.t("LABEL.MUSIC_QUEUE")} aria_expanded={Some(*queue_open)} onclick={toggle_queue} />
                    </span>
                </div>
            </div>
        </div>
    }
}

fn cover_image(track: &MusicTrackDto) -> Html {
    match track.cover_url.as_deref() {
        Some(cover_url) => html! {
            <img class="tp__music-player-bar__cover" src={cover_url_with_size(cover_url, 128)} alt="" />
        },
        None => html! {
            <span class="tp__music-player-bar__cover tp__music-player-bar__cover--empty" aria-hidden="true">
                <AppIcon name="Music" />
            </span>
        },
    }
}

fn queue_panel(
    queue: &[MusicTrackDto],
    current_index: Option<usize>,
    title: &str,
    empty_label: &str,
    move_up_label: &str,
    move_down_label: &str,
    engine: &Rc<super::engine::MusicPlayerEngine>,
) -> Html {
    if queue.is_empty() {
        return html! {
            <div class="tp__music-player-bar__queue">
                <span>{ empty_label.to_string() }</span>
            </div>
        };
    }
    html! {
        <div class="tp__music-player-bar__queue">
            <div class="tp__music-player-bar__queue-title">{ title.to_string() }</div>
            <ul class="tp__music-player-bar__queue-list">
                { for queue.iter().enumerate().map(|(index, track)| {
                    let engine = engine.clone();
                    let engine_up = engine.clone();
                    let engine_down = engine.clone();
                    let last_index = queue.len() - 1;
                    let label = match track.artist.as_deref() {
                        Some(artist) if !artist.is_empty() => format!("{} - {}", track.title, artist),
                        _ => track.title.clone(),
                    };
                    let is_current = current_index == Some(index);
                    html! {
                        <li key={format!("{}-{index}", track.id)} class={if is_current { "tp__music-player-bar__queue-row--current" } else { "" }} aria-current={if is_current { "true" } else { "false" }}>
                            <TextButton
                                name={index.to_string()}
                                title={label.clone()}
                                aria_label={label}
                                onclick={Callback::from(move |name: String| {
                                    if let Ok(index) = name.parse::<usize>() {
                                        engine.play_at(index);
                                    }
                                })}
                            />
                            <IconButton name={format!("queue-up-{index}")} icon="ArrowUp" hint={move_up_label.to_string()} aria_label={move_up_label.to_string()} aria_disabled={Some(index == 0)} onclick={Callback::from(move |_: (String, MouseEvent)| { if index > 0 { engine_up.move_in_queue(index, index - 1); } })} />
                            <IconButton name={format!("queue-down-{index}")} icon="ArrowDown" hint={move_down_label.to_string()} aria_label={move_down_label.to_string()} aria_disabled={Some(index == last_index)} onclick={Callback::from(move |_: (String, MouseEvent)| { if index < last_index { engine_down.move_in_queue(index, index + 1); } })} />
                        </li>
                    }
                }) }
            </ul>
        </div>
    }
}

#[cfg(test)]
mod tests {
    use super::super::engine::PlayerEvent;
    use std::rc::Rc;
    use yew::Callback;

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
