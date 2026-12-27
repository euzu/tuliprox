//! Sound and subtitle choice of the web player: the pure model, the stored preference and the menus.

use super::media::{self, VideoTrack, VideoTracksPayload};
use crate::{
    app::components::{menu_item::MenuItem, popup_menu::PopupMenu, TextButton},
    i18n::{use_translation, YewI18n},
    utils::{get_local_storage_item, set_local_storage_item},
};
use std::rc::Rc;
use web_sys::{Element, HtmlElement, MouseEvent};
use yew::prelude::*;

/// localStorage key of the last chosen sound language.
pub(super) const AUDIO_LANGUAGE_KEY: &str = "tp-webplayer-audio-language";
/// localStorage key of the last chosen subtitle language, or of the off choice.
pub(super) const SUBTITLE_LANGUAGE_KEY: &str = "tp-webplayer-subtitle-language";
/// The stored value when the user last chose subtitles off.
const SUBTITLE_OFF: &str = "off";
/// Prefix for a stored language code.
const LANG_PREFIX: &str = "lang:";
/// Prefix for a stored track name (used when the track has no language).
const NAME_PREFIX: &str = "name:";
/// Menu item name of the subtitles off entry.
pub(super) const OFF_ITEM: &str = "off";

/// What the user last chose for one kind of track.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(super) enum TrackPreference {
    /// Nothing chosen yet; the title keeps its own default.
    #[default]
    Unset,
    /// Subtitles off.
    Off,
    /// A normalized language code.
    Language(String),
    /// Lowercased name of a track without a language.
    Name(String),
}

/// The preference for a stored value. Only subtitles know the off choice.
pub(super) fn parse_preference(stored: Option<&str>, allow_off: bool) -> TrackPreference {
    let Some(value) = stored.map(str::trim).filter(|value| !value.is_empty()) else {
        return TrackPreference::Unset;
    };
    if allow_off && value.eq_ignore_ascii_case(SUBTITLE_OFF) {
        return TrackPreference::Off;
    }
    if let Some(rest) = value.strip_prefix(LANG_PREFIX) {
        let lang = normalize_language(rest);
        return if lang.is_empty() { TrackPreference::Unset } else { TrackPreference::Language(lang) };
    }
    if let Some(rest) = value.strip_prefix(NAME_PREFIX) {
        let name = rest.trim().to_ascii_lowercase();
        return if name.is_empty() { TrackPreference::Unset } else { TrackPreference::Name(name) };
    }
    TrackPreference::Unset
}

/// The primary language subtag in lower case, with common three-letter codes folded to two letters.
pub(super) fn normalize_language(code: &str) -> String {
    let primary = code.trim().to_ascii_lowercase();
    let primary = primary.split(['-', '_']).next().unwrap_or_default().to_string();
    match primary.as_str() {
        "eng" => "en".to_string(),
        "deu" | "ger" => "de".to_string(),
        "fra" | "fre" => "fr".to_string(),
        "spa" => "es".to_string(),
        "rus" => "ru".to_string(),
        "tur" => "tr".to_string(),
        "ara" => "ar".to_string(),
        "por" => "pt".to_string(),
        "ita" => "it".to_string(),
        "nld" | "dut" => "nl".to_string(),
        "pol" => "pl".to_string(),
        "jpn" => "ja".to_string(),
        "kor" => "ko".to_string(),
        "zho" | "chi" => "zh".to_string(),
        _ => primary,
    }
}

/// What is stored for a chosen track: its language, or its name when it has none.
pub(super) fn preference_value(track: &VideoTrack) -> String {
    let language = normalize_language(&track.language);
    if !language.is_empty() {
        return format!("{LANG_PREFIX}{language}");
    }
    let name = track.name.trim().to_ascii_lowercase();
    if name.is_empty() {
        String::new()
    } else {
        format!("{NAME_PREFIX}{name}")
    }
}

/// Whether `track` matches the stored preference.
fn matches_preference(track: &VideoTrack, wanted: &TrackPreference) -> bool {
    match wanted {
        TrackPreference::Unset | TrackPreference::Off => false,
        TrackPreference::Language(lang) => {
            let wanted = normalize_language(lang);
            !wanted.is_empty() && normalize_language(&track.language) == wanted
        }
        TrackPreference::Name(name) => !name.is_empty() && track.name.trim().to_ascii_lowercase() == *name,
    }
}

/// The index of the chosen entry, or `None` when no entry is chosen.
pub(super) fn selected_index(tracks: &[VideoTrack]) -> Option<usize> { tracks.iter().position(|track| track.selected) }

/// Whether the sound button is there: only when there is a choice.
pub(super) const fn show_audio_menu(tracks: &[VideoTrack]) -> bool { tracks.len() >= 2 }

/// Whether the subtitle button is there: only when there is a choice.
pub(super) const fn show_subtitle_menu(tracks: &[VideoTrack]) -> bool { !tracks.is_empty() }

/// The label of a track: its name, else its language name, else the fallback for its place.
pub(super) fn track_label(track: &VideoTrack, language_name: Option<&str>, fallback: &str) -> String {
    let name = track.name.trim();
    if !name.is_empty() {
        return name.to_string();
    }
    match language_name.map(str::trim).filter(|value| !value.is_empty()) {
        Some(value) => value.to_string(),
        None => fallback.to_string(),
    }
}

/// The track a stored preference asks for: the default one matching it, else a forced one, else the first.
fn preferred_index(tracks: &[VideoTrack], wanted: &TrackPreference) -> Option<usize> {
    let matching: Vec<usize> = tracks
        .iter()
        .enumerate()
        .filter(|(_, track)| matches_preference(track, wanted))
        .map(|(index, _)| index)
        .collect();
    matching
        .iter()
        .copied()
        .find(|&index| tracks[index].is_default || tracks[index].forced)
        .or_else(|| matching.first().copied())
}

/// What a stored preference asks of `tracks`: `None` keeps the current choice, `Some(None)` switches
/// subtitles off and `Some(Some(id))` chooses that track. A choice that already plays asks for nothing.
pub(super) fn desired_choice(tracks: &[VideoTrack], preference: &TrackPreference) -> Option<Option<String>> {
    match preference {
        TrackPreference::Unset => None,
        TrackPreference::Off => selected_index(tracks).map(|_| None),
        TrackPreference::Language(_) | TrackPreference::Name(_) => preferred_index(tracks, preference)
            .and_then(|index| (selected_index(tracks) != Some(index)).then(|| Some(tracks[index].id.clone()))),
    }
}

/// Asks for the stored choice when a list of tracks appears, and never again for the same list, so
/// that a choice made in the menu of the browser stays.
#[derive(Debug, Default)]
pub(super) struct StoredChoice {
    seen: Vec<String>,
}

impl StoredChoice {
    /// Like [`desired_choice`], but only for a list that differs from the last one.
    pub(super) fn for_tracks(&mut self, tracks: &[VideoTrack], preference: &TrackPreference) -> Option<Option<String>> {
        if self.seen.iter().eq(tracks.iter().map(|track| &track.id)) {
            return None;
        }
        self.seen = tracks.iter().map(|track| track.id.clone()).collect();
        desired_choice(tracks, preference)
    }
}

/// The stored preferences of sound and subtitles.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub(super) struct StoredTrackPreferences {
    pub(super) audio: TrackPreference,
    pub(super) subtitles: TrackPreference,
}

impl StoredTrackPreferences {
    /// The preferences kept in localStorage.
    pub(super) fn load() -> Self {
        Self {
            audio: parse_preference(get_local_storage_item(AUDIO_LANGUAGE_KEY).as_deref(), false),
            subtitles: parse_preference(get_local_storage_item(SUBTITLE_LANGUAGE_KEY).as_deref(), true),
        }
    }
}

/// Keeps the language of a chosen sound track for the next title.
pub(super) fn store_audio_preference(track: &VideoTrack) {
    set_local_storage_item(AUDIO_LANGUAGE_KEY, &preference_value(track));
}

/// Keeps the language of a chosen subtitle track for the next title.
pub(super) fn store_subtitle_preference(track: &VideoTrack) {
    set_local_storage_item(SUBTITLE_LANGUAGE_KEY, &preference_value(track));
}

/// Keeps the off choice for subtitles.
pub(super) fn store_subtitle_off() { set_local_storage_item(SUBTITLE_LANGUAGE_KEY, SUBTITLE_OFF); }

/// Which menu is open.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TrackMenu {
    Audio,
    Subtitles,
}

/// The label of one track in the active language.
fn label_for(translate: &YewI18n, locale: &str, track: &VideoTrack, index: usize) -> String {
    let language_name = media::language_name(&track.language, locale);
    let fallback = translate.t("LABEL.WEB_PLAYER_TRACK_NUMBER").replace("{number}", &(index + 1).to_string());
    track_label(track, language_name.as_deref(), &fallback)
}

/// The label of the chosen entry, when one plays.
fn chosen_label(translate: &YewI18n, locale: &str, tracks: &[VideoTrack]) -> Option<String> {
    selected_index(tracks).map(|index| label_for(translate, locale, &tracks[index], index))
}

/// The sound items of a menu, with the check mark on the playing track.
pub(super) fn audio_items(
    translate: &YewI18n,
    locale: &str,
    tracks: &[VideoTrack],
    onclick: &Callback<(String, MouseEvent)>,
) -> Html {
    html! {
        <>
            { for tracks.iter().enumerate().map(|(index, track)| {
                let chosen = track.selected;
                html! {
                    <MenuItem
                        name={track.id.clone()}
                        label={label_for(translate, locale, track, index)}
                        icon={if chosen { "CheckMark" } else { "" }}
                        class={if chosen { "tp__web-player-tracks__item active" } else { "tp__web-player-tracks__item" }}
                        onclick={onclick.clone()}
                    />
                }
            }) }
        </>
    }
}

/// The subtitle items of a menu: the off entry first, then the tracks, with the check mark
/// on the playing entry, or on off when no track plays.
pub(super) fn subtitle_items(
    translate: &YewI18n,
    locale: &str,
    tracks: &[VideoTrack],
    onclick: &Callback<(String, MouseEvent)>,
) -> Html {
    let off_chosen = selected_index(tracks).is_none();
    html! {
        <>
            <MenuItem
                name={OFF_ITEM}
                label={translate.t("LABEL.WEB_PLAYER_SUBTITLES_OFF")}
                icon={if off_chosen { "CheckMark" } else { "" }}
                class={if off_chosen { "tp__web-player-tracks__item active" } else { "tp__web-player-tracks__item" }}
                onclick={onclick.clone()}
            />
            { for tracks.iter().enumerate().map(|(index, track)| {
                let chosen = track.selected;
                html! {
                    <MenuItem
                        name={track.id.clone()}
                        label={label_for(translate, locale, track, index)}
                        icon={if chosen { "CheckMark" } else { "" }}
                        class={if chosen { "tp__web-player-tracks__item active" } else { "tp__web-player-tracks__item" }}
                        onclick={onclick.clone()}
                    />
                }
            }) }
        </>
    }
}

/// The props of the track choice below the picture.
#[derive(Properties, Clone, PartialEq)]
pub(super) struct WebPlayerTracksProps {
    /// The sound and subtitle tracks of the title that plays.
    pub(super) tracks: Rc<VideoTracksPayload>,
    /// Asked to play the sound track with this id.
    #[prop_or_default]
    pub(super) on_choose_audio: Callback<String>,
    /// Asked to play the subtitle track with this id, or to switch subtitles off with `None`.
    #[prop_or_default]
    pub(super) on_choose_subtitle: Callback<Option<String>>,
    /// The active language, for the names of track languages.
    #[prop_or_default]
    pub(super) locale: String,
}

/// One button for sound and one for subtitles, each only when there is a choice.
#[component]
pub(super) fn WebPlayerTracks(props: &WebPlayerTracksProps) -> Html {
    let translate = use_translation();
    let open_menu = use_state(|| None::<TrackMenu>);
    let popup_anchor = use_state(|| None::<Element>);
    let audio_anchor = use_node_ref();
    let subtitle_anchor = use_node_ref();
    let audio_button_ref = use_node_ref();
    let subtitle_button_ref = use_node_ref();
    let return_focus = use_mut_ref(|| None::<NodeRef>);

    let on_close = {
        let (open_menu, return_focus) = (open_menu.clone(), return_focus.clone());
        use_callback((), move |(), ()| {
            open_menu.set(None);
            if let Some(button_ref) = return_focus.borrow_mut().take() {
                if let Some(button) = button_ref.cast::<HtmlElement>() {
                    let _ = button.focus();
                }
            }
        })
    };
    let on_open_audio = {
        let (open_menu, popup_anchor, audio_anchor, audio_button_ref, return_focus) = (
            open_menu.clone(),
            popup_anchor.clone(),
            audio_anchor.clone(),
            audio_button_ref.clone(),
            return_focus.clone(),
        );
        use_callback((), move |_: String, ()| {
            *return_focus.borrow_mut() = Some(audio_button_ref.clone());
            popup_anchor.set(audio_anchor.cast::<Element>());
            open_menu.set(Some(TrackMenu::Audio));
        })
    };
    let on_open_subtitles = {
        let (open_menu, popup_anchor, subtitle_anchor, subtitle_button_ref, return_focus) = (
            open_menu.clone(),
            popup_anchor.clone(),
            subtitle_anchor.clone(),
            subtitle_button_ref.clone(),
            return_focus.clone(),
        );
        use_callback((), move |_: String, ()| {
            *return_focus.borrow_mut() = Some(subtitle_button_ref.clone());
            popup_anchor.set(subtitle_anchor.cast::<Element>());
            open_menu.set(Some(TrackMenu::Subtitles));
        })
    };
    let on_audio_picked = {
        let (emit, on_close) = (props.on_choose_audio.clone(), on_close.clone());
        use_callback(props.on_choose_audio.clone(), move |(name, _event): (String, MouseEvent), _| {
            emit.emit(name);
            on_close.emit(());
        })
    };
    let on_subtitle_picked = {
        let (emit, on_close) = (props.on_choose_subtitle.clone(), on_close.clone());
        use_callback(props.on_choose_subtitle.clone(), move |(name, _event): (String, MouseEvent), _| {
            emit.emit(if name == OFF_ITEM { None } else { Some(name) });
            on_close.emit(());
        })
    };

    let audio_button = show_audio_menu(&props.tracks.audio).then(|| {
        let chosen = chosen_label(&translate, &props.locale, &props.tracks.audio);
        let title = match chosen {
            Some(label) => format!("{}: {}", translate.t("LABEL.WEB_PLAYER_AUDIO_TRACK"), label),
            None => translate.t("LABEL.WEB_PLAYER_AUDIO_TRACK"),
        };
        html! {
            <span class="tp__web-player-tracks__anchor" ref={audio_anchor.clone()}>
                <TextButton
                    button_ref={Some(audio_button_ref.clone())}
                    name="audio-track"
                    icon="Volume"
                    title={title.clone()}
                    hint={title}
                    aria_haspopup="menu"
                    onclick={on_open_audio.clone()}
                />
            </span>
        }
    });
    let subtitle_button = show_subtitle_menu(&props.tracks.subtitles).then(|| {
        let chosen = chosen_label(&translate, &props.locale, &props.tracks.subtitles)
            .unwrap_or_else(|| translate.t("LABEL.WEB_PLAYER_SUBTITLES_OFF"));
        let title = format!("{}: {}", translate.t("LABEL.WEB_PLAYER_SUBTITLES"), chosen);
        html! {
            <span class="tp__web-player-tracks__anchor" ref={subtitle_anchor.clone()}>
                <TextButton
                    button_ref={Some(subtitle_button_ref.clone())}
                    name="subtitle-track"
                    icon="Language"
                    title={title.clone()}
                    hint={title}
                    aria_haspopup="menu"
                    onclick={on_open_subtitles.clone()}
                />
            </span>
        }
    });

    let audio_menu = html! {
        <PopupMenu
            is_open={*open_menu == Some(TrackMenu::Audio)}
            anchor_ref={(*popup_anchor).clone()}
            on_close={on_close.clone()}
        >
            { audio_items(&translate, &props.locale, &props.tracks.audio, &on_audio_picked) }
        </PopupMenu>
    };
    let subtitle_menu = html! {
        <PopupMenu
            is_open={*open_menu == Some(TrackMenu::Subtitles)}
            anchor_ref={(*popup_anchor).clone()}
            on_close={on_close.clone()}
        >
            { subtitle_items(&translate, &props.locale, &props.tracks.subtitles, &on_subtitle_picked) }
        </PopupMenu>
    };

    html! {
        <>
            { audio_button }
            { subtitle_button }
            { audio_menu }
            { subtitle_menu }
        </>
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn track(id: &str, name: &str, language: &str) -> VideoTrack {
        VideoTrack {
            id: id.to_string(),
            name: name.to_string(),
            language: language.to_string(),
            ..VideoTrack::default()
        }
    }

    fn selected(id: &str, name: &str, language: &str) -> VideoTrack {
        VideoTrack { selected: true, ..track(id, name, language) }
    }

    #[test]
    fn label_prefers_name_then_language_name_then_fallback() {
        assert_eq!(
            track_label(&track("a", "Director commentary", "en"), Some("English"), "Track 1"),
            "Director commentary"
        );
        assert_eq!(track_label(&track("a", "  ", "en"), Some("Englisch"), "Track 1"), "Englisch");
        assert_eq!(track_label(&track("a", "", "en"), None, "Track 2"), "Track 2");
        assert_eq!(track_label(&track("a", "", ""), Some("  "), "Track 3"), "Track 3");
    }

    #[test]
    fn menus_show_only_when_there_is_a_choice() {
        assert!(!show_audio_menu(&[]));
        assert!(!show_audio_menu(&[selected("a", "", "en")]));
        assert!(show_audio_menu(&[track("a", "", "en"), track("b", "", "de")]));
        assert!(!show_subtitle_menu(&[]));
        assert!(show_subtitle_menu(&[track("s", "", "en")]));
    }

    #[test]
    fn selected_index_finds_the_playing_entry() {
        assert_eq!(selected_index(&[]), None);
        assert_eq!(selected_index(&[track("a", "", "en"), track("b", "", "de")]), None);
        assert_eq!(selected_index(&[track("a", "", "en"), selected("b", "", "de")]), Some(1));
    }

    #[test]
    fn language_codes_normalize_to_the_primary_subtag() {
        assert_eq!(normalize_language("en"), "en");
        assert_eq!(normalize_language("EN-us"), "en");
        assert_eq!(normalize_language(" eng "), "en");
        assert_eq!(normalize_language("de_DE"), "de");
        assert_eq!(normalize_language("ger"), "de");
        assert_eq!(normalize_language("pt-BR"), "pt");
        assert_eq!(normalize_language(""), "");
    }

    #[test]
    fn stored_preferences_parse_unset_off_and_language() {
        assert_eq!(parse_preference(None, true), TrackPreference::Unset);
        assert_eq!(parse_preference(Some(""), true), TrackPreference::Unset);
        assert_eq!(parse_preference(Some("  "), false), TrackPreference::Unset);
        assert_eq!(parse_preference(Some("off"), true), TrackPreference::Off);
        assert_eq!(parse_preference(Some("OFF"), true), TrackPreference::Off);
        assert_eq!(parse_preference(Some("lang:"), true), TrackPreference::Unset);
        assert_eq!(parse_preference(Some("name: "), true), TrackPreference::Unset);
        assert_eq!(parse_preference(Some("lang:en-US"), true), TrackPreference::Language("en".to_string()));
        assert_eq!(parse_preference(Some("name:English-AD"), true), TrackPreference::Name("english-ad".to_string()));
        assert_eq!(parse_preference(Some("name:off"), true), TrackPreference::Name("off".to_string()));
        assert_eq!(parse_preference(Some("off"), false), TrackPreference::Unset);
        assert_eq!(parse_preference(Some("en-US"), true), TrackPreference::Unset, "neither a language nor a name");
    }

    #[test]
    fn preference_value_uses_language_else_name() {
        assert_eq!(preference_value(&track("a", "German", "deu")), "lang:de");
        assert_eq!(preference_value(&track("a", "English-AD", "")), "name:english-ad");
        assert_eq!(preference_value(&track("a", "  ", "")), "");
    }

    fn audio_tracks() -> Vec<VideoTrack> {
        vec![selected("a-en", "", "en"), track("a-de", "", "de"), track("a-fr", "French", "fr")]
    }

    #[test]
    fn desired_choice_repeats_a_stored_language_on_the_next_title() {
        let stored = TrackPreference::Language("de".to_string());
        assert_eq!(desired_choice(&audio_tracks(), &stored), Some(Some("a-de".to_string())));
        // Codes that only share the primary subtag count as the same language.
        let stored = TrackPreference::Language(normalize_language("de-AT"));
        assert_eq!(desired_choice(&audio_tracks(), &stored), Some(Some("a-de".to_string())));
        let stored = TrackPreference::Language("ger".to_string());
        assert_eq!(desired_choice(&audio_tracks(), &stored), Some(Some("a-de".to_string())));
    }

    #[test]
    fn desired_choice_asks_for_nothing_when_the_choice_already_plays() {
        let stored = TrackPreference::Language("en".to_string());
        assert_eq!(desired_choice(&audio_tracks(), &stored), None);
        assert_eq!(desired_choice(&audio_tracks(), &TrackPreference::Unset), None);
    }

    #[test]
    fn desired_choice_keeps_the_default_without_the_stored_language() {
        let stored = TrackPreference::Language("es".to_string());
        assert_eq!(desired_choice(&audio_tracks(), &stored), None);
        assert_eq!(desired_choice(&[], &stored), None);
    }

    #[test]
    fn desired_choice_prefers_the_default_or_forced_track_of_the_language() {
        let mut tracks = vec![track("a-de-copy", "", "de"), track("a-en", "", "en")];
        tracks.push(VideoTrack { is_default: true, ..track("a-de", "", "de") });
        let stored = TrackPreference::Language("de".to_string());
        assert_eq!(desired_choice(&tracks, &stored), Some(Some("a-de".to_string())));

        let mut tracks = vec![track("s-de-copy", "", "de")];
        tracks.push(VideoTrack { forced: true, ..track("s-de", "", "de") });
        assert_eq!(desired_choice(&tracks, &stored), Some(Some("s-de".to_string())));
    }

    #[test]
    fn desired_choice_matches_a_track_by_its_name_without_cutting_subtags() {
        let ad = track("a-ad", "English-AD", "");
        let stored = parse_preference(Some(&preference_value(&ad)), false);
        assert_eq!(stored, TrackPreference::Name("english-ad".to_string()));
        let tracks = vec![selected("a-en", "English", "en"), ad.clone()];
        assert_eq!(desired_choice(&tracks, &stored), Some(Some("a-ad".to_string())));

        // A language preference stays on languages and does not match a track name.
        let named_like_code = vec![selected("a-de", "", "de"), track("a-en-name", "en", "")];
        assert_eq!(desired_choice(&named_like_code, &TrackPreference::Language("en".to_string())), None);
    }

    #[test]
    fn desired_choice_turns_subtitles_off_only_when_some_play() {
        assert_eq!(desired_choice(&audio_tracks(), &TrackPreference::Off), Some(None));
        let off = vec![track("s-en", "", "en"), track("s-de", "", "de")];
        assert_eq!(desired_choice(&off, &TrackPreference::Off), None);
    }

    #[test]
    fn a_stored_choice_is_asked_for_once_per_list() {
        let stored = TrackPreference::Language("de".to_string());
        let mut choice = StoredChoice::default();
        assert_eq!(choice.for_tracks(&[], &stored), None);
        let english = vec![track("s-en", "", "en")];
        assert_eq!(choice.for_tracks(&english, &stored), None);
        let both = vec![track("s-en", "", "en"), track("s-de", "", "de")];
        assert_eq!(choice.for_tracks(&both, &stored), Some(Some("s-de".to_string())), "it came later");
        assert_eq!(choice.for_tracks(&both, &stored), None, "turned off in the browser");
    }

    #[test]
    fn desired_choice_picks_stored_subtitles_by_language() {
        let subtitles = vec![track("s-en", "", "en"), track("s-de", "", "de")];
        let stored = TrackPreference::Language("de".to_string());
        assert_eq!(desired_choice(&subtitles, &stored), Some(Some("s-de".to_string())));
        let playing = vec![track("s-en", "", "en"), selected("s-de", "", "de")];
        assert_eq!(desired_choice(&playing, &stored), None);
    }
}
