//! Admin metadata editing for the playlist explorer music view:
//! the selection context every track table reads, the sticky bulk
//! bar, and the single-track and bulk edit dialogs. The context
//! only exists when the signed-in web user holds `library.write`;
//! without it no checkboxes, edit entries or bulk bar render.

use super::{
    cards::CoverImage,
    model::{
        build_bulk_request, bulk_album_artist_state, bulk_album_state, bulk_artist_state, bulk_genres_state,
        bulk_year_state, BulkMetadataEdits,
    },
};
use crate::{
    app::components::{input::Input, Checkbox, CustomDialog, TextButton},
    hooks::use_service_context,
    i18n::use_translation,
};
use shared::model::{MusicTrackDto, MusicTrackMetadataDto, MusicTrackMetadataSetDto};
use std::{collections::BTreeSet, rc::Rc};
use yew::{platform::spawn_local, prelude::*};

/// Shared edit state of the admin music view: the selected track
/// ids, the track whose editor is open, and the bulk dialog flag.
#[derive(Clone, PartialEq)]
pub struct MusicEditController {
    selected: UseStateHandle<BTreeSet<String>>,
    editor: UseStateHandle<Option<MusicTrackDto>>,
    bulk_open: UseStateHandle<bool>,
    on_refresh: Callback<()>,
}

impl MusicEditController {
    #[must_use]
    pub fn selected_ids(&self) -> BTreeSet<String> { (*self.selected).clone() }

    #[must_use]
    pub fn is_selected(&self, id: &str) -> bool { self.selected.contains(id) }

    pub fn toggle(&self, track: &MusicTrackDto) {
        let mut next = (*self.selected).clone();
        if next.contains(&track.id) {
            next.remove(&track.id);
        } else {
            next.insert(track.id.clone());
        }
        self.selected.set(next);
    }

    pub fn select_all(&self, tracks: &[MusicTrackDto]) { self.set_selected(tracks, true); }

    /// Sets the selection state of many tracks in one update.
    /// Toggling one by one would clone the same render snapshot
    /// each time and lose every change but the last.
    pub fn set_selected(&self, tracks: &[MusicTrackDto], selected: bool) {
        let ids: Vec<String> = tracks.iter().map(|track| track.id.clone()).collect();
        self.selected.set(selected_after_batch(&self.selected, &ids, selected));
    }

    pub fn clear_selection(&self) { self.selected.set(BTreeSet::new()); }

    pub fn open_editor(&self, track: MusicTrackDto) { self.editor.set(Some(track)); }

    pub fn close_editor(&self) { self.editor.set(None); }

    pub fn editor_track(&self) -> Option<MusicTrackDto> { (*self.editor).clone() }

    pub fn open_bulk(&self) { self.bulk_open.set(true); }

    pub fn close_bulk(&self) { self.bulk_open.set(false); }

    pub fn bulk_is_open(&self) -> bool { *self.bulk_open }

    pub fn refresh(&self) { self.on_refresh.emit(()); }
}

/// The selection after one batch update of `ids`.
fn selected_after_batch(current: &BTreeSet<String>, ids: &[String], selected: bool) -> BTreeSet<String> {
    let mut next = current.clone();
    for id in ids {
        if selected {
            next.insert(id.clone());
        } else {
            next.remove(id);
        }
    }
    next
}

/// Whether the metadata editor may open: the read endpoint that
/// loads a track needs `library.read`, the writes need
/// `library.write`, so editing requires both.
pub fn metadata_edit_allowed(can_read: bool, can_write: bool) -> bool { can_read && can_write }

/// The edit controller of the surrounding admin music view, when
/// editing is available. Absent in the user music tab and for
/// readers without `library.write`.
#[hook]
pub fn use_music_edit() -> Option<Rc<MusicEditController>> { use_context::<Rc<MusicEditController>>() }

/// The i18n key of one field source badge.
fn source_label_key(source: &str) -> &'static str {
    match source {
        "override" => "LABEL.MUSIC_METADATA_SOURCE_OVERRIDE",
        "tag" => "LABEL.MUSIC_METADATA_SOURCE_TAG",
        "embedded" => "LABEL.MUSIC_METADATA_SOURCE_EMBEDDED",
        "folder" => "LABEL.MUSIC_METADATA_SOURCE_FOLDER",
        "deezer" => "LABEL.MUSIC_METADATA_SOURCE_DEEZER",
        "musicbrainz" => "LABEL.MUSIC_METADATA_SOURCE_MUSICBRAINZ",
        _ => "LABEL.MUSIC_METADATA_SOURCE_DERIVED",
    }
}

#[derive(Properties, PartialEq)]
pub struct MusicEditProviderProps {
    pub can_edit: bool,
    pub on_refresh: Callback<()>,
    pub children: Children,
}

/// Provides the edit controller around the admin music tab and
/// renders the bulk bar and dialogs. Without `library.write` the
/// children render plain, exactly like the read-only view before.
#[component]
pub fn MusicEditProvider(props: &MusicEditProviderProps) -> Html {
    // Hooks run before the branch: Yew requires the same hook
    // order on every render, so `can_edit` flipping must not
    // change which hooks fire.
    let selected = use_state(BTreeSet::new);
    let editor = use_state(|| None::<MusicTrackDto>);
    let bulk_open = use_state(|| false);
    if !props.can_edit {
        return html! { <>{ props.children.clone() }</> };
    }
    let controller = Rc::new(MusicEditController { selected, editor, bulk_open, on_refresh: props.on_refresh.clone() });
    html! {
        <ContextProvider<Rc<MusicEditController>> context={controller.clone()}>
            { props.children.clone() }
            <MusicBulkBar controller={controller.clone()} />
            if let Some(track) = controller.editor_track() {
                <TrackMetadataEditDialog track={track} controller={controller.clone()} />
            }
            if controller.bulk_is_open() {
                <BulkMetadataDialog controller={controller.clone()} />
            }
        </ContextProvider<Rc<MusicEditController>>>
    }
}

#[derive(Properties, PartialEq)]
pub struct MusicBulkBarProps {
    pub controller: Rc<MusicEditController>,
}

/// The sticky bulk action bar over the track tables: the edit
/// action for the current selection plus the run-targets hint.
#[component]
pub fn MusicBulkBar(props: &MusicBulkBarProps) -> Html {
    let translate = use_translation();
    let count = props.controller.selected_ids().len();
    if count == 0 {
        return html! {};
    }
    let controller = props.controller.clone();
    let open_bulk = Callback::from(move |_: String| controller.open_bulk());
    let controller = props.controller.clone();
    let clear = Callback::from(move |_: String| controller.clear_selection());
    html! {
        <div class="tp__music-tab__bulk-bar">
            <TextButton
                name="music-bulk-edit"
                class="primary"
                title={translate.t("LABEL.MUSIC_BULK_EDIT_COUNT").replace("{count}", &count.to_string())}
                onclick={open_bulk}
            />
            <TextButton
                name="music-bulk-clear"
                class="secondary"
                title={translate.t("LABEL.MUSIC_CLEAR_SELECTION")}
                onclick={clear}
            />
            <span class="tp__music-tab__bulk-bar__hint">{ translate.t("LABEL.MUSIC_METADATA_RUN_TARGETS_HINT") }</span>
        </div>
    }
}

#[derive(Properties, PartialEq)]
pub struct MetadataFieldProps {
    pub name: String,
    pub label: String,
    #[prop_or_default]
    pub source: Option<String>,
    #[prop_or_default]
    pub placeholder: Option<String>,
    #[prop_or_default]
    pub disabled: bool,
    pub value: String,
    pub on_change: Callback<String>,
    #[prop_or_default]
    pub on_reset: Option<Callback<String>>,
}

/// One labelled metadata input with its source badge and optional
/// per-field reset. The reset clears the override on save.
#[component]
pub fn MetadataField(props: &MetadataFieldProps) -> Html {
    let translate = use_translation();
    let on_change = props.on_change.clone();
    let on_input = Callback::from(move |value: String| on_change.emit(value));
    let badge = props.source.as_deref().map(|source| {
        html! {
            <span class="tp__music-edit__source">{ translate.t(source_label_key(source)) }</span>
        }
    });
    let reset = props.on_reset.as_ref().map(|on_reset| {
        let on_reset = on_reset.clone();
        let name = props.name.clone();
        html! {
            <TextButton
                name={format!("{}-reset", props.name)}
                class="tertiary tp__music-edit__reset"
                title={translate.t("LABEL.MUSIC_METADATA_RESET")}
                onclick={Callback::from(move |_: String| on_reset.emit(name.clone()))}
            />
        }
    });
    html! {
        <div class="tp__music-edit__field">
            <div class="tp__music-edit__field-head">
                <span class="tp__music-edit__label">{ &props.label }</span>
                { badge }
                { reset }
            </div>
            <Input
                name={props.name.clone()}
                value={props.value.clone()}
                placeholder={props.placeholder.clone()}
                disabled={props.disabled}
                on_change={Some(on_input)}
            />
        </div>
    }
}

/// Parses one optional number field text. Empty text reads as
/// `None` (no value); non-numeric text fails.
fn parse_number_field(text: &str) -> Result<Option<u32>, ()> {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    trimmed.parse::<u32>().map(Some).map_err(|_| ())
}

/// One text field edit against its loaded effective text: the
/// outer `None` leaves the override untouched, `Some(None)`
/// clears it (reset click or emptied text), `Some(Some(value))`
/// sets the trimmed value.
fn text_patch(current: &str, original: &str, cleared: bool) -> Option<Option<String>> {
    if cleared {
        return Some(None);
    }
    if current == original {
        return None;
    }
    let trimmed = current.trim();
    if trimmed.is_empty() {
        Some(None)
    } else {
        Some(Some(trimmed.to_string()))
    }
}

fn should_reset_editor_fields(loaded_for_track: Option<&str>, fetched_track_id: &str) -> bool {
    loaded_for_track != Some(fetched_track_id)
}

fn collect_bulk_metadata_loads(
    expected_len: usize,
    results: Vec<Option<MusicTrackMetadataDto>>,
) -> Result<Vec<MusicTrackMetadataDto>, ()> {
    let items: Vec<MusicTrackMetadataDto> = results.into_iter().flatten().collect();
    if items.len() != expected_len || (expected_len > 0 && items.is_empty()) {
        return Err(());
    }
    Ok(items)
}

#[derive(Properties, PartialEq)]
pub struct TrackMetadataEditDialogProps {
    pub track: MusicTrackDto,
    pub controller: Rc<MusicEditController>,
}

/// The single-track edit dialog: every editable field with its
/// source badge and reset, plus custom cover upload and removal.
/// Cover actions apply at once; field edits apply on save.
#[component]
pub fn TrackMetadataEditDialog(props: &TrackMetadataEditDialogProps) -> Html {
    let services = use_service_context();
    let translate = use_translation();
    let track = props.track.clone();
    let controller = props.controller.clone();
    let loaded = use_state(|| None::<Rc<MusicTrackMetadataDto>>);
    let fetch_tick = use_state(|| 0u32);
    let texts = use_state(std::collections::HashMap::<&'static str, String>::new);
    let cleared = use_state(BTreeSet::<&'static str>::new);
    let cover_file = use_state(|| None::<web_sys::File>);
    let busy = use_state(|| false);
    let load_failed = use_state(|| false);
    let cover_input_ref = use_node_ref();
    let fetch_generation = use_mut_ref(|| 0u64);
    let loaded_track_id = use_mut_ref(|| None::<String>);

    {
        let loaded = loaded.clone();
        let texts = texts.clone();
        let cleared = cleared.clone();
        let load_failed = load_failed.clone();
        let service = Rc::clone(&services.music);
        let toastr = Rc::clone(&services.toastr);
        let translate = translate.clone();
        let fetch_generation = fetch_generation.clone();
        let loaded_track_id = loaded_track_id.clone();
        let track_id = track.id.clone();
        use_effect_with((track_id.clone(), *fetch_tick), move |(track_id, _)| {
            let generation = {
                let mut gen = fetch_generation.borrow_mut();
                *gen += 1;
                *gen
            };
            let loaded = loaded.clone();
            let texts = texts.clone();
            let cleared = cleared.clone();
            let load_failed = load_failed.clone();
            let service = service.clone();
            let toastr = toastr.clone();
            let translate = translate.clone();
            let fetch_generation = fetch_generation.clone();
            let cleanup_generation = fetch_generation.clone();
            let loaded_track_id = loaded_track_id.clone();
            let track_id = track_id.clone();
            spawn_local(async move {
                let result = service.get_track_metadata(&track_id).await;
                if *fetch_generation.borrow() != generation {
                    return;
                }
                match result {
                    Ok(Some(dto)) => {
                        if should_reset_editor_fields(loaded_track_id.borrow().as_deref(), &dto.id) {
                            let mut values = std::collections::HashMap::new();
                            values.insert("title", dto.title.clone().unwrap_or_default());
                            values.insert("artist", dto.artist.clone().unwrap_or_default());
                            values.insert("album_artist", dto.album_artist.clone().unwrap_or_default());
                            values.insert("album", dto.album.clone().unwrap_or_default());
                            values.insert("genre", dto.genres.join(", "));
                            values.insert("year", dto.year.map_or_else(String::new, |v| v.to_string()));
                            values.insert("track", dto.track.map_or_else(String::new, |v| v.to_string()));
                            values.insert("disc", dto.disc.map_or_else(String::new, |v| v.to_string()));
                            texts.set(values);
                            cleared.set(BTreeSet::new());
                        }
                        *loaded_track_id.borrow_mut() = Some(dto.id.clone());
                        load_failed.set(false);
                        loaded.set(Some(dto));
                    }
                    // A failed or empty answer must not leave the
                    // dialog on its loading text forever.
                    Ok(None) | Err(_) => {
                        if loaded_track_id.borrow().as_deref() == Some(track_id.as_str()) {
                            toastr.error(translate.t("LABEL.MUSIC_METADATA_LOAD_FAILED"));
                        } else {
                            load_failed.set(true);
                        }
                    }
                }
            });
            move || {
                *cleanup_generation.borrow_mut() += 1;
            }
        });
    }

    let Some(dto) = (*loaded).clone() else {
        let close_load = {
            let controller = controller.clone();
            Callback::from(move |_: String| controller.close_editor())
        };
        let body = if *load_failed {
            html! {
                <>
                    <p class="tp__music-tab__dialog-hint">{ translate.t("LABEL.MUSIC_METADATA_LOAD_FAILED") }</p>
                    <div class="tp__music-edit__cover-actions">
                        <TextButton class="secondary" name="music-metadata-load-close" icon="Cancel" title={translate.t("LABEL.CANCEL")} onclick={close_load} />
                    </div>
                </>
            }
        } else {
            html! { <p class="tp__music-tab__dialog-hint">{ translate.t("LABEL.MUSIC_METADATA_LOADING") }</p> }
        };
        return html! {
            <CustomDialog open=true class="tp__music-tab__dialog" modal=true aria_label={Some(translate.t("LABEL.MUSIC_EDIT_METADATA"))} on_close={Some(Callback::from(move |()| controller.close_editor()))}>
                <h2>{ translate.t("LABEL.MUSIC_EDIT_METADATA") }</h2>
                <div class="tp__music-tab__dialog-body">
                    { body }
                </div>
            </CustomDialog>
        };
    };

    let text_of = |name: &'static str| texts.get(name).cloned().unwrap_or_default();
    let originals: [(&'static str, String); 8] = [
        ("title", dto.title.clone().unwrap_or_default()),
        ("artist", dto.artist.clone().unwrap_or_default()),
        ("album_artist", dto.album_artist.clone().unwrap_or_default()),
        ("album", dto.album.clone().unwrap_or_default()),
        ("genre", dto.genres.join(", ")),
        ("year", dto.year.map_or_else(String::new, |v| v.to_string())),
        ("track", dto.track.map_or_else(String::new, |v| v.to_string())),
        ("disc", dto.disc.map_or_else(String::new, |v| v.to_string())),
    ];
    let sources: [(&'static str, &str); 8] = [
        ("title", dto.title_source.as_str()),
        ("artist", dto.artist_source.as_str()),
        ("album_artist", dto.album_artist_source.as_str()),
        ("album", dto.album_source.as_str()),
        ("genre", dto.genre_source.as_str()),
        ("year", dto.year_source.as_str()),
        ("track", dto.track_source.as_str()),
        ("disc", dto.disc_source.as_str()),
    ];

    let field = |name: &'static str, label_key: &'static str| {
        let texts = texts.clone();
        let cleared = cleared.clone();
        let is_cleared = cleared.contains(name);
        let source = sources.iter().find(|(field_name, _)| *field_name == name).map(|(_, source)| source.to_string());
        let on_change = Callback::from(move |value: String| {
            let mut next = (*texts).clone();
            next.insert(name, value);
            texts.set(next);
        });
        let on_reset = (source.as_deref() == Some("override") && !is_cleared).then(|| {
            let cleared = cleared.clone();
            Callback::from(move |_: String| {
                let mut next = (*cleared).clone();
                next.insert(name);
                cleared.set(next);
            })
        });
        html! {
            <MetadataField
                name={format!("music-metadata-{name}")}
                label={translate.t(label_key)}
                source={source}
                value={text_of(name)}
                disabled={is_cleared}
                on_change={on_change}
                on_reset={on_reset}
            />
        }
    };

    let close = {
        let controller = controller.clone();
        Callback::from(move |_: String| controller.close_editor())
    };
    let on_dialog_close = {
        let controller = controller.clone();
        Callback::from(move |()| controller.close_editor())
    };

    let save = {
        let service = Rc::clone(&services.music);
        let toastr = Rc::clone(&services.toastr);
        let translate = translate.clone();
        let controller = controller.clone();
        let busy = busy.clone();
        let track_id = track.id.clone();
        let texts_now = (*texts).clone();
        let cleared_now = (*cleared).clone();
        let originals_now: Vec<(&'static str, String)> = originals.to_vec();
        Callback::from(move |_: String| {
            if *busy {
                return;
            }
            let original_of = |name: &str| {
                originals_now
                    .iter()
                    .find(|(field, _)| *field == name)
                    .map(|(_, value)| value.clone())
                    .unwrap_or_default()
            };
            let text = |name: &'static str| texts_now.get(name).cloned().unwrap_or_default();
            let cleared_has = |name: &str| cleared_now.contains(name);
            let number_patch = |name: &'static str| -> Result<Option<Option<u32>>, ()> {
                if cleared_has(name) {
                    return Ok(Some(None));
                }
                if text(name) == original_of(name) {
                    return Ok(None);
                }
                Ok(Some(parse_number_field(&text(name))?))
            };
            let patch = (|| -> Result<MusicTrackMetadataSetDto, ()> {
                let genres = if cleared_has("genre") {
                    Some(None)
                } else if text("genre") == original_of("genre") {
                    None
                } else {
                    let values: Vec<String> = text("genre")
                        .split(',')
                        .map(|part| part.trim().to_string())
                        .filter(|part| !part.is_empty())
                        .collect();
                    if values.is_empty() {
                        Some(None)
                    } else {
                        Some(Some(values))
                    }
                };
                Ok(MusicTrackMetadataSetDto {
                    title: text_patch(&text("title"), &original_of("title"), cleared_has("title")),
                    artist: text_patch(&text("artist"), &original_of("artist"), cleared_has("artist")),
                    album_artist: text_patch(
                        &text("album_artist"),
                        &original_of("album_artist"),
                        cleared_has("album_artist"),
                    ),
                    album: text_patch(&text("album"), &original_of("album"), cleared_has("album")),
                    genres,
                    year: number_patch("year")?,
                    track: number_patch("track")?,
                    disc: number_patch("disc")?,
                })
            })();
            let Ok(patch) = patch else {
                toastr.error(translate.t("LABEL.MUSIC_METADATA_INVALID"));
                return;
            };
            busy.set(true);
            let service = service.clone();
            let toastr = toastr.clone();
            let translate = translate.clone();
            let controller = controller.clone();
            let busy = busy.clone();
            let track_id = track_id.clone();
            spawn_local(async move {
                match service.put_track_metadata(&track_id, &patch).await {
                    Ok(_) => {
                        toastr.success(translate.t("LABEL.MUSIC_METADATA_SAVED").replace("{count}", "1"));
                        controller.refresh();
                        controller.close_editor();
                    }
                    Err(_) => toastr.error(translate.t("LABEL.MUSIC_METADATA_SAVE_FAILED")),
                }
                busy.set(false);
            });
        })
    };

    let on_cover_file = {
        let cover_file = cover_file.clone();
        Callback::from(move |event: Event| {
            let input: web_sys::HtmlInputElement = event.target_unchecked_into();
            cover_file.set(input.files().and_then(|files| files.get(0)));
        })
    };
    let upload_cover = {
        let service = Rc::clone(&services.music);
        let toastr = Rc::clone(&services.toastr);
        let translate = translate.clone();
        let controller = controller.clone();
        let cover_file = cover_file.clone();
        let fetch_tick = fetch_tick.clone();
        let track_id = track.id.clone();
        Callback::from(move |_: String| {
            let Some(file) = (*cover_file).clone() else { return };
            let service = service.clone();
            let toastr = toastr.clone();
            let translate = translate.clone();
            let controller = controller.clone();
            let fetch_tick = fetch_tick.clone();
            let track_id = track_id.clone();
            spawn_local(async move {
                match service.upload_track_cover(&[track_id], &file).await {
                    Ok(_) => {
                        toastr.success(translate.t("LABEL.MUSIC_METADATA_SAVED").replace("{count}", "1"));
                        fetch_tick.set(*fetch_tick + 1);
                        controller.refresh();
                    }
                    Err(_) => toastr.error(translate.t("LABEL.MUSIC_METADATA_SAVE_FAILED")),
                }
            });
        })
    };
    let remove_cover = {
        let service = Rc::clone(&services.music);
        let toastr = Rc::clone(&services.toastr);
        let translate = translate.clone();
        let controller = controller.clone();
        let fetch_tick = fetch_tick.clone();
        let track_id = track.id.clone();
        Callback::from(move |_: String| {
            let service = service.clone();
            let toastr = toastr.clone();
            let translate = translate.clone();
            let controller = controller.clone();
            let fetch_tick = fetch_tick.clone();
            let track_id = track_id.clone();
            spawn_local(async move {
                match service.delete_track_cover(&[track_id]).await {
                    Ok(_) => {
                        toastr.success(translate.t("LABEL.MUSIC_METADATA_SAVED").replace("{count}", "1"));
                        fetch_tick.set(*fetch_tick + 1);
                        controller.refresh();
                    }
                    Err(_) => toastr.error(translate.t("LABEL.MUSIC_METADATA_SAVE_FAILED")),
                }
            });
        })
    };

    let cover_source = dto.cover_source.clone();
    html! {
        <CustomDialog
            open=true
            class="tp__music-tab__dialog tp__music-edit__dialog"
            modal=true
            aria_label={Some(translate.t("LABEL.MUSIC_EDIT_METADATA"))}
            on_close={Some(on_dialog_close)}
        >
            <h2>{ translate.t("LABEL.MUSIC_EDIT_METADATA") }</h2>
            <div class="tp__music-tab__dialog-body tp__music-edit__body">
                <p class="tp__music-tab__dialog-hint">{ format!("{} - {}", track.title, track.artist.as_deref().unwrap_or_default()) }</p>
                { field("title", "LABEL.TITLE") }
                { field("artist", "LABEL.MUSIC_BROWSE_COL_ARTIST") }
                { field("album_artist", "LABEL.MUSIC_METADATA_ALBUM_ARTIST") }
                { field("album", "LABEL.MUSIC_BROWSE_COL_ALBUM") }
                { field("genre", "LABEL.GENRE") }
                { field("year", "LABEL.MUSIC_INFO_YEAR") }
                { field("track", "LABEL.MUSIC_METADATA_TRACK") }
                { field("disc", "LABEL.MUSIC_METADATA_DISC") }
                <div class="tp__music-edit__cover">
                    <div class="tp__music-edit__field-head">
                        <span class="tp__music-edit__label">{ translate.t("LABEL.MUSIC_METADATA_COVER") }</span>
                        { cover_source.as_ref().map(|source| html! { <span class="tp__music-edit__source">{ translate.t(source_label_key(source)) }</span> }) }
                    </div>
                    <CoverImage cover_url={dto.cover_url.clone()} size={128} class="tp__music-edit__cover-image" generated_id={track.id.clone()} generated_name={track.title.clone()} />
                    <input ref={cover_input_ref.clone()} type="file" accept="image/jpeg,image/png" class="tp__music-edit__file" onchange={on_cover_file} />
                    <div class="tp__music-edit__cover-actions">
                        <TextButton name="music-metadata-cover-choose" class="secondary" title={translate.t("LABEL.MUSIC_METADATA_CHOOSE_COVER")} onclick={Callback::from(move |_: String| {
                            if let Some(input) = cover_input_ref.cast::<web_sys::HtmlInputElement>() {
                                input.click();
                            }
                        })} />
                        { (*cover_file).as_ref().map(|file| html! { <span class="tp__music-tab__dialog-hint">{ file.name() }</span> }) }
                    </div>
                    <div class="tp__music-edit__cover-actions">
                        <TextButton name="music-metadata-cover-upload" class="secondary" title={translate.t("LABEL.MUSIC_METADATA_UPLOAD_COVER")} disabled={cover_file.is_none()} onclick={upload_cover} />
                        if dto.has_custom_cover {
                            <TextButton name="music-metadata-cover-remove" class="secondary" title={translate.t("LABEL.MUSIC_METADATA_REMOVE_COVER")} onclick={remove_cover} />
                        }
                    </div>
                    <p class="tp__music-tab__dialog-hint">{ translate.t("LABEL.MUSIC_METADATA_COVER_HINT") }</p>
                </div>
            </div>
            <div class="tp__dialog__toolbar">
                <TextButton class="secondary" name="music-metadata-cancel" icon="Cancel" title={translate.t("LABEL.CANCEL")} onclick={close} />
                <TextButton class="primary" name="music-metadata-save" icon="Ok" title={translate.t("LABEL.SAVE")} disabled={*busy} onclick={save} />
            </div>
        </CustomDialog>
    }
}

#[derive(Properties, PartialEq)]
pub struct BulkMetadataDialogProps {
    pub controller: Rc<MusicEditController>,
}

/// The bulk edit dialog: artist, album artist, album, genre, year
/// and a shared cover for the whole selection, plus optional
/// renumbering by file name. Mixed fields show the mixed
/// placeholder and stay untouched until edited.
#[component]
pub fn BulkMetadataDialog(props: &BulkMetadataDialogProps) -> Html {
    let services = use_service_context();
    let translate = use_translation();
    let controller = props.controller.clone();
    let ids = use_state(|| controller.selected_ids().iter().cloned().collect::<Vec<String>>());
    let loaded = use_state(|| None::<Rc<Vec<MusicTrackMetadataDto>>>);
    let texts = use_state(std::collections::HashMap::<&'static str, String>::new);
    let initials = use_state(std::collections::HashMap::<&'static str, String>::new);
    let renumber = use_state(|| false);
    let cover_file = use_state(|| None::<web_sys::File>);
    let busy = use_state(|| false);
    let load_failed = use_state(|| false);
    let cover_input_ref = use_node_ref();
    let fetch_generation = use_mut_ref(|| 0u64);

    {
        let loaded = loaded.clone();
        let texts = texts.clone();
        let initials = initials.clone();
        let load_failed = load_failed.clone();
        let service = Rc::clone(&services.music);
        let fetch_generation = fetch_generation.clone();
        let selected = (*ids).clone();
        use_effect_with(selected.clone(), move |selected| {
            let generation = {
                let mut gen = fetch_generation.borrow_mut();
                *gen += 1;
                *gen
            };
            let loaded = loaded.clone();
            let texts = texts.clone();
            let initials = initials.clone();
            let load_failed = load_failed.clone();
            let service = service.clone();
            let fetch_generation = fetch_generation.clone();
            let cleanup_generation = fetch_generation.clone();
            let selected = selected.clone();
            spawn_local(async move {
                let results = load_bulk_metadata_using(&selected, |id| service.get_track_metadata(id)).await;
                if *fetch_generation.borrow() != generation {
                    return;
                }
                let Ok(items) = collect_bulk_metadata_loads(selected.len(), results) else {
                    load_failed.set(true);
                    return;
                };
                let initial =
                    |name: &'static str, value: String, map: &mut std::collections::HashMap<&'static str, String>| {
                        map.insert(name, value);
                    };
                let mut values: std::collections::HashMap<&'static str, String> = std::collections::HashMap::new();
                let mut starts: std::collections::HashMap<&'static str, String> = std::collections::HashMap::new();
                for (name, value) in [
                    ("artist", bulk_artist_state(&items).common().cloned().unwrap_or_default()),
                    ("album_artist", bulk_album_artist_state(&items).common().cloned().unwrap_or_default()),
                    ("album", bulk_album_state(&items).common().cloned().unwrap_or_default()),
                    ("genre", bulk_genres_state(&items).common().map_or_else(String::new, |genres| genres.join(", "))),
                    (
                        "year",
                        bulk_year_state(&items).common().map_or_else(String::new, std::string::ToString::to_string),
                    ),
                ] {
                    initial(name, value.clone(), &mut values);
                    initial(name, value, &mut starts);
                }
                texts.set(values);
                initials.set(starts);
                loaded.set(Some(Rc::new(items)));
            });
            move || {
                *cleanup_generation.borrow_mut() += 1;
            }
        });
    }

    let close = {
        let controller = controller.clone();
        Callback::from(move |_: String| controller.close_bulk())
    };
    let on_dialog_close = {
        let controller = controller.clone();
        Callback::from(move |()| controller.close_bulk())
    };

    let Some(items) = (*loaded).clone() else {
        let body = if *load_failed {
            let controller = controller.clone();
            html! {
                <>
                    <p class="tp__music-tab__dialog-hint">{ translate.t("LABEL.MUSIC_METADATA_LOAD_FAILED") }</p>
                    <div class="tp__music-edit__cover-actions">
                        <TextButton class="secondary" name="music-bulk-load-close" icon="Cancel" title={translate.t("LABEL.CANCEL")} onclick={Callback::from(move |_: String| controller.close_bulk())} />
                    </div>
                </>
            }
        } else {
            html! { <p class="tp__music-tab__dialog-hint">{ translate.t("LABEL.MUSIC_METADATA_LOADING") }</p> }
        };
        return html! {
            <CustomDialog open=true class="tp__music-tab__dialog" modal=true aria_label={Some(translate.t("LABEL.MUSIC_BULK_EDIT"))} on_close={Some(Callback::from(move |()| controller.close_bulk()))}>
                <h2>{ translate.t("LABEL.MUSIC_BULK_EDIT") }</h2>
                <div class="tp__music-tab__dialog-body">
                    { body }
                </div>
            </CustomDialog>
        };
    };
    let items: Vec<MusicTrackMetadataDto> = (*items).clone();
    let text_of = |name: &'static str| texts.get(name).cloned().unwrap_or_default();
    let mixed_placeholder = translate.t("LABEL.MUSIC_METADATA_MIXED");

    let field = |name: &'static str, label_key: &'static str, mixed: bool| {
        let texts = texts.clone();
        let on_change = Callback::from(move |value: String| {
            let mut next = (*texts).clone();
            next.insert(name, value);
            texts.set(next);
        });
        html! {
            <MetadataField
                name={format!("music-bulk-{name}")}
                label={translate.t(label_key)}
                placeholder={mixed.then(|| mixed_placeholder.clone())}
                value={text_of(name)}
                on_change={on_change}
            />
        }
    };

    let on_renumber = {
        let renumber = renumber.clone();
        Callback::from(move |event: Event| {
            let input: web_sys::HtmlInputElement = event.target_unchecked_into();
            renumber.set(input.checked());
        })
    };
    let on_cover_file = {
        let cover_file = cover_file.clone();
        Callback::from(move |event: Event| {
            let input: web_sys::HtmlInputElement = event.target_unchecked_into();
            cover_file.set(input.files().and_then(|files| files.get(0)));
        })
    };

    let save = {
        let service = Rc::clone(&services.music);
        let toastr = Rc::clone(&services.toastr);
        let translate = translate.clone();
        let controller = controller.clone();
        let busy = busy.clone();
        let selected = (*ids).clone();
        let texts_now = (*texts).clone();
        let initials_now = (*initials).clone();
        let renumber_now = *renumber;
        Callback::from(move |_: String| {
            if *busy {
                return;
            }
            let text = |name: &'static str| texts_now.get(name).cloned().unwrap_or_default();
            let was_edited = |name: &'static str| text(name) != initials_now.get(name).cloned().unwrap_or_default();
            let edited_text = |name: &'static str| -> Option<String> {
                if was_edited(name) {
                    let trimmed = text(name).trim().to_string();
                    (!trimmed.is_empty()).then_some(trimmed)
                } else {
                    None
                }
            };
            let year = match (was_edited("year"), parse_number_field(&text("year"))) {
                (true, Ok(Some(year))) => Some(year),
                (true, Ok(None)) => None,
                (false, _) => None,
                (true, Err(())) => {
                    toastr.error(translate.t("LABEL.MUSIC_METADATA_INVALID"));
                    return;
                }
            };
            let genres = was_edited("genre").then(|| {
                text("genre")
                    .split(',')
                    .map(|part| part.trim().to_string())
                    .filter(|part| !part.is_empty())
                    .collect::<Vec<String>>()
            });
            // A field edited down to empty clears its override instead
            // of staying untouched: edited-to-empty must not read as
            // "leave the stored value alone".
            let mut clear_fields: Vec<String> = Vec::new();
            for name in ["artist", "album_artist", "album"] {
                if was_edited(name) && text(name).trim().is_empty() {
                    clear_fields.push(name.to_string());
                }
            }
            if was_edited("year") && matches!(parse_number_field(&text("year")), Ok(None)) {
                clear_fields.push("year".to_string());
            }
            let edits = BulkMetadataEdits {
                artist: edited_text("artist"),
                album_artist: edited_text("album_artist"),
                album: edited_text("album"),
                genres,
                year,
                clear_fields,
                renumber_by_filename: renumber_now,
            };
            let request = build_bulk_request(&selected, &edits);
            busy.set(true);
            let service = service.clone();
            let toastr = toastr.clone();
            let translate = translate.clone();
            let controller = controller.clone();
            let busy = busy.clone();
            spawn_local(async move {
                match service.post_bulk_metadata(&request).await {
                    Ok(Some(result)) => {
                        toastr.success(
                            translate.t("LABEL.MUSIC_METADATA_SAVED").replace("{count}", &result.updated.to_string()),
                        );
                        controller.clear_selection();
                        controller.refresh();
                        controller.close_bulk();
                    }
                    _ => toastr.error(translate.t("LABEL.MUSIC_METADATA_SAVE_FAILED")),
                }
                busy.set(false);
            });
        })
    };

    let upload_cover = {
        let service = Rc::clone(&services.music);
        let toastr = Rc::clone(&services.toastr);
        let translate = translate.clone();
        let controller = controller.clone();
        let cover_file = cover_file.clone();
        let selected = (*ids).clone();
        Callback::from(move |_: String| {
            let Some(file) = (*cover_file).clone() else { return };
            let service = service.clone();
            let toastr = toastr.clone();
            let translate = translate.clone();
            let controller = controller.clone();
            let selected = selected.clone();
            spawn_local(async move {
                match service.upload_track_cover(&selected, &file).await {
                    Ok(result) => {
                        toastr.success(
                            translate.t("LABEL.MUSIC_METADATA_SAVED").replace("{count}", &result.updated.to_string()),
                        );
                        controller.refresh();
                        controller.close_bulk();
                    }
                    Err(_) => toastr.error(translate.t("LABEL.MUSIC_METADATA_SAVE_FAILED")),
                }
            });
        })
    };

    html! {
        <CustomDialog
            open=true
            class="tp__music-tab__dialog tp__music-edit__dialog"
            modal=true
            aria_label={Some(translate.t("LABEL.MUSIC_BULK_EDIT"))}
            on_close={Some(on_dialog_close)}
        >
            <h2>{ translate.t("LABEL.MUSIC_BULK_EDIT_COUNT").replace("{count}", &ids.len().to_string()) }</h2>
            <div class="tp__music-tab__dialog-body tp__music-edit__body">
                <p class="tp__music-tab__dialog-hint">{ translate.t("LABEL.MUSIC_METADATA_RUN_TARGETS_HINT") }</p>
                { field("artist", "LABEL.MUSIC_BROWSE_COL_ARTIST", bulk_artist_state(&items).is_mixed()) }
                { field("album_artist", "LABEL.MUSIC_METADATA_ALBUM_ARTIST", bulk_album_artist_state(&items).is_mixed()) }
                { field("album", "LABEL.MUSIC_BROWSE_COL_ALBUM", bulk_album_state(&items).is_mixed()) }
                { field("genre", "LABEL.GENRE", bulk_genres_state(&items).is_mixed()) }
                { field("year", "LABEL.MUSIC_INFO_YEAR", bulk_year_state(&items).is_mixed()) }
                <div class="tp__music-edit__cover">
                    <div class="tp__music-edit__field-head">
                        <span class="tp__music-edit__label">{ translate.t("LABEL.MUSIC_METADATA_COVER") }</span>
                    </div>
                    <input ref={cover_input_ref.clone()} type="file" accept="image/jpeg,image/png" class="tp__music-edit__file" onchange={on_cover_file} />
                    <div class="tp__music-edit__cover-actions">
                        <TextButton name="music-bulk-cover-choose" class="secondary" title={translate.t("LABEL.MUSIC_METADATA_CHOOSE_COVER")} onclick={Callback::from(move |_: String| {
                            if let Some(input) = cover_input_ref.cast::<web_sys::HtmlInputElement>() {
                                input.click();
                            }
                        })} />
                        { (*cover_file).as_ref().map(|file| html! { <span class="tp__music-tab__dialog-hint">{ file.name() }</span> }) }
                        <TextButton name="music-bulk-cover-upload" class="secondary" title={translate.t("LABEL.MUSIC_METADATA_UPLOAD_COVER")} disabled={cover_file.is_none()} onclick={upload_cover} />
                    </div>
                    <p class="tp__music-tab__dialog-hint">{ translate.t("LABEL.MUSIC_METADATA_COVER_HINT") }</p>
                </div>
                <label class="tp__music-edit__renumber">
                    <Checkbox checked={*renumber} onchange={on_renumber} />
                    <span>{ translate.t("LABEL.MUSIC_METADATA_RENUMBER") }</span>
                </label>
            </div>
            <div class="tp__dialog__toolbar">
                <TextButton class="secondary" name="music-bulk-cancel" icon="Cancel" title={translate.t("LABEL.CANCEL")} onclick={close} />
                <TextButton class="primary" name="music-bulk-save" icon="Ok" title={translate.t("LABEL.SAVE")} disabled={*busy} onclick={save} />
            </div>
        </CustomDialog>
    }
}

const BULK_METADATA_FETCH_CONCURRENCY: usize = 12;

async fn load_bulk_metadata_using<'a, F, Fut, E>(selected: &'a [String], fetch: F) -> Vec<Option<MusicTrackMetadataDto>>
where
    F: Fn(&'a str) -> Fut,
    Fut: std::future::Future<Output = Result<Option<Rc<MusicTrackMetadataDto>>, E>>,
{
    crate::utils::join_bounded(selected.iter().map(|id| fetch(id)), BULK_METADATA_FETCH_CONCURRENCY)
        .await
        .into_iter()
        .map(|res| res.ok().flatten().map(|dto| (*dto).clone()))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn batch_selection_updates_every_track_in_one_set() {
        let current = BTreeSet::from(["keep".to_string(), "b".to_string()]);
        let page = vec!["a".to_string(), "b".to_string(), "c".to_string()];
        assert_eq!(
            selected_after_batch(&current, &page, true),
            BTreeSet::from(["a".to_string(), "b".to_string(), "c".to_string(), "keep".to_string()])
        );
        assert_eq!(selected_after_batch(&current, &page, false), BTreeSet::from(["keep".to_string()]));
    }

    #[test]
    fn metadata_editing_requires_read_and_write_permission() {
        assert!(metadata_edit_allowed(true, true));
        assert!(!metadata_edit_allowed(true, false));
        assert!(!metadata_edit_allowed(false, true), "the load endpoint needs the read permission");
        assert!(!metadata_edit_allowed(false, false));
    }

    #[test]
    fn same_track_cover_refresh_preserves_unsaved_editor_fields() {
        assert!(should_reset_editor_fields(None, "track-1"));
        assert!(should_reset_editor_fields(Some("track-1"), "track-2"));
        assert!(!should_reset_editor_fields(Some("track-1"), "track-1"));
    }

    #[test]
    fn bulk_metadata_load_fails_when_any_selected_track_fails_to_load() {
        let dto = MusicTrackMetadataDto {
            id: "t1".to_string(),
            title: Some("Song".to_string()),
            title_source: "tag".to_string(),
            artist: None,
            artist_source: "tag".to_string(),
            album_artist: None,
            album_artist_source: "tag".to_string(),
            album: None,
            album_source: "tag".to_string(),
            genres: vec![],
            genre_source: "tag".to_string(),
            year: None,
            year_source: "tag".to_string(),
            track: None,
            track_source: "tag".to_string(),
            disc: None,
            disc_source: "tag".to_string(),
            cover_url: None,
            cover_source: None,
            has_custom_cover: false,
        };
        assert_eq!(collect_bulk_metadata_loads(2, vec![Some(dto.clone()), None]), Err(()));
        assert_eq!(collect_bulk_metadata_loads(1, vec![Some(dto.clone())]), Ok(vec![dto]));
    }

    #[test]
    fn bulk_metadata_fetch_bounds_in_flight_requests() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        struct YieldOnce(bool);
        impl std::future::Future for YieldOnce {
            type Output = ();
            fn poll(mut self: std::pin::Pin<&mut Self>, cx: &mut std::task::Context<'_>) -> std::task::Poll<()> {
                if self.0 {
                    std::task::Poll::Ready(())
                } else {
                    self.0 = true;
                    cx.waker().wake_by_ref();
                    std::task::Poll::Pending
                }
            }
        }

        let ids: Vec<String> = (1..=25).map(|i| format!("t{i}")).collect();
        let in_flight = Rc::new(AtomicUsize::new(0));
        let peak = Rc::new(AtomicUsize::new(0));
        let loaded = futures::executor::block_on(load_bulk_metadata_using(&ids, |id| {
            let in_flight = Rc::clone(&in_flight);
            let peak = Rc::clone(&peak);
            let id = id.to_string();
            async move {
                let current = in_flight.fetch_add(1, Ordering::SeqCst) + 1;
                peak.fetch_max(current, Ordering::SeqCst);
                YieldOnce(false).await;
                in_flight.fetch_sub(1, Ordering::SeqCst);
                Ok::<_, ()>(Some(Rc::new(MusicTrackMetadataDto {
                    id,
                    title: None,
                    title_source: "tag".to_string(),
                    artist: None,
                    artist_source: "tag".to_string(),
                    album_artist: None,
                    album_artist_source: "tag".to_string(),
                    album: None,
                    album_source: "tag".to_string(),
                    genres: vec![],
                    genre_source: "tag".to_string(),
                    year: None,
                    year_source: "tag".to_string(),
                    track: None,
                    track_source: "tag".to_string(),
                    disc: None,
                    disc_source: "tag".to_string(),
                    cover_url: None,
                    cover_source: None,
                    has_custom_cover: false,
                })))
            }
        }));
        assert_eq!(loaded.len(), 25);
        assert_eq!(loaded[24].as_ref().map(|d| d.id.as_str()), Some("t25"));
        assert!(
            peak.load(Ordering::SeqCst) <= 12,
            "peak concurrency {} exceeded limit 12",
            peak.load(Ordering::SeqCst)
        );
    }
}
