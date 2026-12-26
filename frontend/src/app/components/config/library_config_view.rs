use crate::{
    app::{
        components::{
            config::{
                config_page::{ConfigForm, ConfigPage},
                config_tabs::{ConfigTab, ConfigTabs},
                config_view_context::ConfigViewContext,
                use_emit_mapped,
            },
            dto_field_id,
            input::Input,
            number_input::NumberInput,
            select::Select,
            Card, Chip, DropDownOption, DropDownSelection, IconButton, TextButton, ToggleSwitch,
        },
        context::ConfigContext,
    },
    config_field, config_field_bool, config_field_child, edit_field_bool, edit_field_list, edit_field_number_u32,
    edit_field_text, generate_form_reducer,
    i18n::use_translation,
    model::DialogResult,
    services::DialogService,
};
use shared::model::{
    LibraryConfigDto, LibraryContentType, LibraryMetadataConfigDto, LibraryMetadataFormat,
    LibraryMetadataReadConfigDto, LibraryPlaylistConfigDto, LibraryScanDirectoryDto, ThumbnailConfigDto,
};
use std::rc::Rc;
use yew::{platform::spawn_local, prelude::*};

/// Builds the change callback for one boolean column of the scan directory table.
fn scan_directory_toggle(
    form: &UseReducerHandle<LibraryConfigFormState>,
    set: fn(&mut LibraryScanDirectoryDto, bool),
) -> Callback<(usize, bool)> {
    let form = form.clone();
    Callback::from(move |(idx, value): (usize, bool)| {
        let mut scan_directories = form.form.scan_directories.clone();
        if let Some(dir) = scan_directories.get_mut(idx) {
            set(dir, value);
            form.dispatch(LibraryConfigFormAction::ScanDirectories(scan_directories));
        }
    })
}

crate::app::components::define_table_columns! {
    enum DirectoryColumn {
        Actions => ("actions", "TABLE_COLUMNS.ACTIONS") {
            can_hide: false,
            content: false,
        },
        Path => ("path", "LABEL.PATH"),
        Name => ("name", "LABEL.NAME"),
        ContentType => ("content_type", "LABEL.CONTENT_TYPE"),
        Enabled => ("enabled", "LABEL.ENABLED"),
        Recursive => ("recursive", "LABEL.RECURSIVE"),
        FollowSymlinks => ("follow_symlinks", "LABEL.FOLLOW_SYMLINKS"),
        NamePattern => ("name_pattern", "LABEL.NAME_PATTERN"),
    }
}

const LABEL_ENABLED: &str = "LABEL.ENABLED";
const LABEL_SCAN_DIRECTORIES: &str = "LABEL.SCAN_DIRECTORIES";
const LABEL_ADD_DIRECTORY: &str = "LABEL.ADD_DIRECTORY";
const LABEL_SUPPORTED_VOD_EXTENSIONS: &str = "LABEL.SUPPORTED_VOD_EXTENSIONS";
const LABEL_SUPPORTED_AUDIO_EXTENSIONS: &str = "LABEL.SUPPORTED_AUDIO_EXTENSIONS";
const LABEL_METADATA: &str = "LABEL.METADATA";
const LABEL_PLAYLIST: &str = "LABEL.PLAYLIST";
const LABEL_MOVIE_CATEGORY: &str = "LABEL.MOVIE_CATEGORY";
const LABEL_SERIES_CATEGORY: &str = "LABEL.SERIES_CATEGORY";
const LABEL_MUSIC_CATEGORY: &str = "LABEL.MUSIC_CATEGORY";
const LABEL_READ_EXISTING: &str = "LABEL.READ_EXISTING";
const LABEL_KODI: &str = "LABEL.KODI";
const LABEL_JELLYFIN: &str = "LABEL.JELLYFIN";
const LABEL_PLEX: &str = "LABEL.PLEX";
const LABEL_FALLBACK_TO_FILENAME: &str = "LABEL.FALLBACK_TO_FILENAME";
const LABEL_ADD_EXTENSION: &str = "LABEL.ADD_EXTENSION";
const LABEL_AUTO: &str = "LABEL.AUTO";
const LABEL_MOVIE: &str = "LABEL.MOVIE";
const LABEL_SERIES: &str = "LABEL.SERIES";
const LABEL_MUSIC: &str = "LABEL.MUSIC";
const LABEL_FORMATS: &str = "LABEL.FORMATS";
const LABEL_ADD_FORMAT: &str = "LABEL.ADD_FORMAT";
const LABEL_MAX_RADIO_TRANSCODE: &str = "LABEL.MAX_RADIO_TRANSCODE";
const LABEL_THUMBNAILS: &str = "LABEL.THUMBNAILS";
const LABEL_WIDTH: &str = "LABEL.WIDTH";
const LABEL_HEIGHT: &str = "LABEL.HEIGHT";
const LABEL_TAB_GENERAL: &str = "LABEL.LIBRARY_TAB_GENERAL";
const TAB_GENERAL: &str = "general";
const TAB_METADATA: &str = "metadata";
const TAB_PLAYLIST: &str = "playlist";
#[cfg(test)]
pub(crate) const LIBRARY_TAB_IDS: [&str; 3] = [TAB_GENERAL, TAB_METADATA, TAB_PLAYLIST];
const TYPE_AUTO: &str = "Auto";
const TYPE_MOVIE: &str = "Movie";
const TYPE_SERIES: &str = "Series";
const TYPE_MUSIC: &str = "Music";

fn directory_columns(editable: bool) -> Vec<crate::app::components::TableColumn> {
    let mut columns = DirectoryColumn::columns();
    for (kind, column) in DirectoryColumn::ALL.iter().zip(&mut columns) {
        if *kind == DirectoryColumn::Actions {
            column.available = editable;
        }
        if editable {
            column.can_hide = false;
        }
    }
    columns
}

generate_form_reducer!(
    state: LibraryConfigFormState { form: LibraryConfigDto },
    action_name: LibraryConfigFormAction,
    fields {
        Enabled => enabled: bool,
        MaxRadioTranscodes => max_radio_transcodes: u16,
        SupportedVodExtensions => supported_vod_extensions: Vec<String>,
        SupportedAudioExtensions => supported_audio_extensions: Vec<String>,
        ScanDirectories => scan_directories: Vec<LibraryScanDirectoryDto>,
    }
);

generate_form_reducer!(
    state: LibraryPlaylistConfigFormState { form: LibraryPlaylistConfigDto },
    action_name: LibraryPlaylistConfigFormAction,
    fields {
        MovieCategory => movie_category: String,
        SeriesCategory => series_category: String,
        MusicCategory => music_category: String,
    }
);

generate_form_reducer!(
    state: LibraryMetadataConfigFormState { form: LibraryMetadataConfigDto },
    action_name: LibraryMetadataConfigFormAction,
    fields {
        FallbackToFilename => fallback_to_filename: bool,
        Formats => formats: Vec<LibraryMetadataFormat>,
    }
);

generate_form_reducer!(
    state: LibraryMetadataReadConfigFormState { form: LibraryMetadataReadConfigDto },
    action_name: LibraryMetadataReadConfigFormAction,
    fields {
        Kodi => kodi: bool,
        Jellyfin => jellyfin: bool,
        Plex => plex: bool,
    }
);

generate_form_reducer!(
    state: ThumbnailConfigFormState { form: ThumbnailConfigDto },
    action_name: ThumbnailConfigFormAction,
    fields {
        Enabled => enabled: bool,
        Width => width: u32,
        Height => height: u32,
    }
);

pub(crate) fn clamp_max_radio_transcodes(value: Option<i64>) -> u16 {
    let clamped =
        value.unwrap_or_else(|| i64::from(shared::model::default_max_radio_transcodes())).clamp(1, i64::from(u16::MAX));
    u16::try_from(clamped).unwrap_or(1)
}

#[component]
pub fn LibraryConfigView() -> Html {
    let translate = use_translation();
    let view_columns = use_memo((), |()| directory_columns(false));
    let edit_columns = use_memo((), |()| directory_columns(true));
    let config_ctx = use_context::<ConfigContext>().expect("ConfigContext not found");
    let config_view_ctx = use_context::<ConfigViewContext>().expect("ConfigViewContext not found");
    let dialog = use_context::<DialogService>().expect("Dialog service not found");

    let form_state: UseReducerHandle<LibraryConfigFormState> =
        use_reducer(|| LibraryConfigFormState { form: LibraryConfigDto::default(), modified: false });

    let playlist_state: UseReducerHandle<LibraryPlaylistConfigFormState> =
        use_reducer(|| LibraryPlaylistConfigFormState { form: LibraryPlaylistConfigDto::default(), modified: false });

    let metadata_state: UseReducerHandle<LibraryMetadataConfigFormState> =
        use_reducer(|| LibraryMetadataConfigFormState { form: LibraryMetadataConfigDto::default(), modified: false });

    let metadata_read_state: UseReducerHandle<LibraryMetadataReadConfigFormState> = use_reducer(|| {
        LibraryMetadataReadConfigFormState { form: LibraryMetadataReadConfigDto::default(), modified: false }
    });
    let thumbnail_state: UseReducerHandle<ThumbnailConfigFormState> =
        use_reducer(|| ThumbnailConfigFormState { form: ThumbnailConfigDto::default(), modified: false });

    {
        let form_state = form_state.clone();
        let playlist_state = playlist_state.clone();
        let metadata_state = metadata_state.clone();
        let metadata_read_state = metadata_read_state.clone();
        let thumbnail_state = thumbnail_state.clone();

        let library_cfg = config_ctx.config.as_ref().and_then(|c| c.config.library.clone());
        use_effect_with((library_cfg, *config_view_ctx.edit_mode), move |(library_cfg, _mode)| {
            if let Some(library) = library_cfg {
                form_state.dispatch(LibraryConfigFormAction::SetAll(library.clone()));
                playlist_state.dispatch(LibraryPlaylistConfigFormAction::SetAll(library.playlist.clone()));
                metadata_state.dispatch(LibraryMetadataConfigFormAction::SetAll(library.metadata.clone()));
                metadata_read_state
                    .dispatch(LibraryMetadataReadConfigFormAction::SetAll(library.metadata.read_existing.clone()));
                thumbnail_state.dispatch(ThumbnailConfigFormAction::SetAll(library.thumbnails.clone()));
            } else {
                form_state.dispatch(LibraryConfigFormAction::SetAll(LibraryConfigDto::default()));
                playlist_state.dispatch(LibraryPlaylistConfigFormAction::SetAll(LibraryPlaylistConfigDto::default()));
                metadata_state.dispatch(LibraryMetadataConfigFormAction::SetAll(LibraryMetadataConfigDto::default()));
                metadata_read_state
                    .dispatch(LibraryMetadataReadConfigFormAction::SetAll(LibraryMetadataReadConfigDto::default()));
                thumbnail_state.dispatch(ThumbnailConfigFormAction::SetAll(ThumbnailConfigDto::default()));
            }
            || ()
        });
    }

    {
        use_emit_mapped(
            (
                form_state.form.clone(),
                playlist_state.form.clone(),
                metadata_state.form.clone(),
                metadata_read_state.form.clone(),
                thumbnail_state.form.clone(),
                form_state.modified,
                playlist_state.modified,
                metadata_state.modified,
                metadata_read_state.modified,
                thumbnail_state.modified,
            ),
            config_view_ctx.on_form_change.clone(),
            |(
                form,
                playlist,
                metadata,
                metadata_read,
                thumbnails,
                form_modified,
                playlist_modified,
                metadata_modified,
                metadata_read_modified,
                thumbnail_modified,
            )| {
                let mut new_form = form;
                new_form.playlist = playlist;
                new_form.metadata = metadata;
                new_form.metadata.read_existing = metadata_read;
                new_form.thumbnails = thumbnails;
                let modified = form_modified
                    || playlist_modified
                    || metadata_modified
                    || metadata_read_modified
                    || thumbnail_modified;

                ConfigForm::Library(modified, new_form)
            },
        );
    }

    let get_content_type_options = {
        let translate = translate.clone();
        Callback::from(move |content_type: LibraryContentType| {
            vec![
                DropDownOption {
                    id: TYPE_AUTO.to_string(),
                    label: html! { translate.t(LABEL_AUTO) },
                    selected: content_type == LibraryContentType::Auto,
                },
                DropDownOption {
                    id: TYPE_MOVIE.to_string(),
                    label: html! { translate.t(LABEL_MOVIE) },
                    selected: content_type == LibraryContentType::Movie,
                },
                DropDownOption {
                    id: TYPE_SERIES.to_string(),
                    label: html! { translate.t(LABEL_SERIES) },
                    selected: content_type == LibraryContentType::Series,
                },
                DropDownOption {
                    id: TYPE_MUSIC.to_string(),
                    label: html! { translate.t(LABEL_MUSIC) },
                    selected: content_type == LibraryContentType::Music,
                },
            ]
        })
    };

    let handle_path_change = {
        let form = form_state.clone();
        Callback::from(move |(idx, value): (usize, String)| {
            let mut scan_directories = form.form.scan_directories.clone();
            if idx >= scan_directories.len() {
                return;
            }
            scan_directories[idx].path = value;
            form.dispatch(LibraryConfigFormAction::ScanDirectories(scan_directories));
        })
    };

    let handle_name_change = {
        let form = form_state.clone();
        Callback::from(move |(idx, value): (usize, String)| {
            let mut scan_directories = form.form.scan_directories.clone();
            if idx >= scan_directories.len() {
                return;
            }
            scan_directories[idx].name = value;
            form.dispatch(LibraryConfigFormAction::ScanDirectories(scan_directories));
        })
    };

    let handle_name_pattern_change = {
        let form = form_state.clone();
        Callback::from(move |(idx, value): (usize, String)| {
            let mut scan_directories = form.form.scan_directories.clone();
            if idx >= scan_directories.len() {
                return;
            }
            scan_directories[idx].name_pattern = value;
            form.dispatch(LibraryConfigFormAction::ScanDirectories(scan_directories));
        })
    };

    let handle_enabled_change = scan_directory_toggle(&form_state, |dir, value| dir.enabled = value);

    let handle_recursive_change = scan_directory_toggle(&form_state, |dir, value| dir.recursive = value);

    let handle_follow_symlinks_change = scan_directory_toggle(&form_state, |dir, value| dir.follow_symlinks = value);

    let handle_type_change = {
        let form = form_state.clone();
        Callback::from(move |(idx, selection): (usize, DropDownSelection)| {
            if let DropDownSelection::Single(val) = selection {
                let content_type = match val.as_str() {
                    TYPE_MOVIE => LibraryContentType::Movie,
                    TYPE_SERIES => LibraryContentType::Series,
                    TYPE_MUSIC => LibraryContentType::Music,
                    _ => LibraryContentType::Auto,
                };
                let mut scan_directories = form.form.scan_directories.clone();
                if idx >= scan_directories.len() {
                    return;
                }
                scan_directories[idx].content_type = content_type;
                form.dispatch(LibraryConfigFormAction::ScanDirectories(scan_directories));
            }
        })
    };

    let handle_remove_directory = {
        let form_state = form_state.clone();
        let dialog = dialog.clone();
        let translator = translate.clone();
        Callback::from(move |idx: usize| {
            let form_state = form_state.clone();
            let dialog = dialog.clone();
            let translator = translator.clone();
            spawn_local(async move {
                if dialog.confirm(&translator.t("MESSAGES.CONFIRM_DELETE")).await != DialogResult::Ok {
                    return;
                }
                let mut current_list = form_state.form.scan_directories.clone();
                if idx >= current_list.len() {
                    return;
                }
                current_list.remove(idx);
                form_state.dispatch(LibraryConfigFormAction::ScanDirectories(current_list));
            });
        })
    };

    let handle_add_directory = {
        let form_state = form_state.clone();

        Callback::from(move |_| {
            let new_dir = LibraryScanDirectoryDto::default();
            let mut current_list = form_state.form.scan_directories.clone();
            current_list.push(new_dir);
            form_state.dispatch(LibraryConfigFormAction::ScanDirectories(current_list));
        })
    };

    let render_extensions = |extensions: &Vec<String>, label: &str, help: &str| {
        html! {
            <Card class="tp__config-view__card">
            { config_field_child!(translate.t(label), help, {
               html! {
                 <div class="tp__config-view__tags">
                 for t in extensions.iter() { <Chip label={t.clone()} /> }
                 </div>
                }})}
            </Card>
        }
    };

    let render_scan_directories_view = || {
        let form_state = form_state.clone();
        let translator = translate.clone();
        let render = Callback::from(move |visible: Rc<Vec<usize>>| {
            html! {
                <table class="tp__config-view__table tp__table__table">
                    <thead><tr>{for visible.iter().filter_map(|&index| DirectoryColumn::from_index(index)).map(|column| html! {
                        <th key={column.id()} data-column-id={column.id()}>
                            {translator.t(column.header_label())}
                        </th>
                    })}</tr></thead>
                    <tbody>{for form_state.form.scan_directories.iter().enumerate().map(|(index, directory)| html! {
                        <tr key={index}>{for visible.iter().filter_map(|&index| DirectoryColumn::from_index(index)).map(|column| html! {
                            <td key={column.id()} data-column-id={column.id()}>
                                {match column {
                                    DirectoryColumn::Path => html! {&directory.path},
                                DirectoryColumn::Name => html! {&directory.name},
                                    DirectoryColumn::ContentType => html! {translator.t(match directory.content_type {
                                        LibraryContentType::Auto => LABEL_AUTO,
                                        LibraryContentType::Movie => LABEL_MOVIE,
                                        LibraryContentType::Series => LABEL_SERIES,
                                        LibraryContentType::Recording => "LABEL.RECORDING",
                                        LibraryContentType::Music => LABEL_MUSIC,
                                    })},
                                    DirectoryColumn::Enabled => html! {translator.t(if directory.enabled { "LABEL.ENABLED" } else { "LABEL.DISABLED" })},
                                    DirectoryColumn::Recursive => html! {translator.t(if directory.recursive { "LABEL.ENABLED" } else { "LABEL.DISABLED" })},
                                    DirectoryColumn::FollowSymlinks => html! {translator.t(if directory.follow_symlinks { "LABEL.ENABLED" } else { "LABEL.DISABLED" })},
                                    DirectoryColumn::NamePattern => html! {&directory.name_pattern},
                                    DirectoryColumn::Actions => html! {},
                                }}
                            </td>
                        })}</tr>
                    })}</tbody>
                </table>
            }
        });
        html! { <>
            <h1>{translate.t(LABEL_SCAN_DIRECTORIES)}</h1>
            <crate::app::components::LayoutTable table_id="config.library_directories"
                columns={view_columns.clone()} {render}/>
        </> }
    };
    let render_scan_directories_edit = || {
        let form_state = form_state.clone();
        let translator = translate.clone();
        let on_remove = handle_remove_directory.clone();
        let path_change = handle_path_change.clone();
        let name_change = handle_name_change.clone();
        let enabled_change = handle_enabled_change.clone();
        let recursive_change = handle_recursive_change.clone();
        let follow_symlinks_change = handle_follow_symlinks_change.clone();
        let name_pattern_change = handle_name_pattern_change.clone();
        let type_change = handle_type_change.clone();
        let get_options = get_content_type_options.clone();
        let render = Callback::from(move |visible: Rc<Vec<usize>>| {
            html! {
                <table class="tp__config-view__table tp__table__table">
                    <thead><tr>{for visible.iter().filter_map(|&index| DirectoryColumn::from_index(index)).map(|column| html! {
                        <th key={column.id()} data-column-id={column.id()}
                            style={if column == DirectoryColumn::Actions { Some("width: 50px;") } else { None }}>
                            if column != DirectoryColumn::Actions { {translator.t(column.header_label())} }
                        </th>
                    })}</tr></thead>
                    <tbody>{for form_state.form.scan_directories.iter().enumerate().map(|(idx, dir)| html! {
                        <tr key={idx}>{for visible.iter().filter_map(|&index| DirectoryColumn::from_index(index)).map(|column| {
                            let content = match column {
                                DirectoryColumn::Actions => {
                                    let on_remove = on_remove.clone();
                                    html! {<IconButton name="Delete" icon="Delete" onclick={Callback::from(move |_| on_remove.emit(idx))}/>}
                                }
                                DirectoryColumn::Path => {
                                    let path_change = path_change.clone();
                                    html! {<Input name="path" value={dir.path.clone()}
                                        on_change={Some(Callback::from(move |value| path_change.emit((idx, value))))}/>}
                                }
                                DirectoryColumn::Name => {
                                    let name_change = name_change.clone();
                                    html! {<Input name="name" value={dir.name.clone()}
                                        on_change={Some(Callback::from(move |value| name_change.emit((idx, value))))}/>}
                                }
                                DirectoryColumn::ContentType => {
                                    let type_change = type_change.clone();
                                    html! {<Select name="type" aria_label={Some(translator.t(column.header_label()))} options={Rc::new(get_options.emit(dir.content_type))}
                                        on_select={Callback::from(move |(_, selection)| type_change.emit((idx, selection)))}/>}
                                }
                                DirectoryColumn::Enabled => {
                                    let enabled_change = enabled_change.clone();
                                    html! {<ToggleSwitch value={dir.enabled} readonly={false}
                                        on_change={Callback::from(move |value| enabled_change.emit((idx, value)))}/>}
                                }
                                DirectoryColumn::Recursive => {
                                    let recursive_change = recursive_change.clone();
                                    html! {<ToggleSwitch value={dir.recursive} readonly={false}
                                        on_change={Callback::from(move |value| recursive_change.emit((idx, value)))}/>}
                                }
                                DirectoryColumn::FollowSymlinks => {
                                    let follow_symlinks_change = follow_symlinks_change.clone();
                                    html! {<ToggleSwitch value={dir.follow_symlinks} readonly={false}
                                        on_change={Callback::from(move |value| follow_symlinks_change.emit((idx, value)))}/>}
                                }
                                DirectoryColumn::NamePattern => {
                                    let name_pattern_change = name_pattern_change.clone();
                                    html! {<Input name="name_pattern" value={dir.name_pattern.clone()}
                                        on_change={Some(Callback::from(move |value| name_pattern_change.emit((idx, value))))}/>}
                                }
                            };
                            html! {<td key={column.id()} data-column-id={column.id()}>{content}</td>}
                        })}</tr>
                    })}</tbody>
                </table>
            }
        });
        html! {
           <Card class="tp__config-view__card">
                <div class="tp__library-config-view__card-header tp__config-view-page__header">
                    <h1>{translate.t(LABEL_SCAN_DIRECTORIES)}</h1>
                    <div class="tp__library-config-view__card-header-toolbar">
                        <TextButton class="primary" name="add_directory" icon="Add" title={translate.t(LABEL_ADD_DIRECTORY)} onclick={handle_add_directory.clone()} />
                    </div>
                </div>
                <crate::app::components::LayoutTable table_id="config.library_directories"
                    columns={edit_columns.clone()} {render}/>
                <p class="tp__library-config-view__pattern-help">{translate.t("EXPLANATION.LIBRARY_CONFIG.NAME_PATTERN")}</p>
           </Card>
        }
    };

    let render_view_tabs = || {
        let metadata = &metadata_state.form;
        let playlist = &playlist_state.form;
        let read_existing = &metadata_read_state.form;
        let thumbnails = &thumbnail_state.form;

        let general = html! {
            <>
            <div class="tp__library-config-view__header">
                { config_field_bool!(form_state.form, translate.t(LABEL_ENABLED), enabled) }
                { config_field!(form_state.form, translate.t(LABEL_MAX_RADIO_TRANSCODE), max_radio_transcodes) }
                { render_scan_directories_view() }
            </div>
                { render_extensions(&form_state.form.supported_vod_extensions, LABEL_SUPPORTED_VOD_EXTENSIONS, "LIBRARY_CONFIG.SUPPORTED_VOD_EXTENSIONS") }
                { render_extensions(&form_state.form.supported_audio_extensions, LABEL_SUPPORTED_AUDIO_EXTENSIONS, "LIBRARY_CONFIG.SUPPORTED_AUDIO_EXTENSIONS") }
            </>
        };
        let metadata_card = html! {
                <Card class="tp__config-view__card">
                    <h1>{translate.t(LABEL_METADATA)}</h1>
                    { config_field_bool!(metadata, translate.t(LABEL_FALLBACK_TO_FILENAME), fallback_to_filename) }
                    { config_field_child!(translate.t(LABEL_FORMATS), "LIBRARY_CONFIG.FORMATS", {
                        html! {
                            <div class="tp__config-view__tags">
                                for f in metadata.formats.iter() { <Chip label={format!("{f:?}")} /> }
                            </div>
                        }
                    }) }
                </Card>
        };
        let read_existing_card = html! {
                <Card class="tp__config-view__card">
                    <h1>{translate.t(LABEL_READ_EXISTING)}</h1>
                    { config_field_bool!(read_existing, translate.t(LABEL_KODI), kodi) }
                    { config_field_bool!(read_existing, translate.t(LABEL_JELLYFIN), jellyfin) }
                    { config_field_bool!(read_existing, translate.t(LABEL_PLEX), plex) }
                </Card>
        };
        let playlist_card = html! {
                <Card class="tp__config-view__card">
                    <h1>{translate.t(LABEL_PLAYLIST)}</h1>
                     { config_field!(playlist, translate.t(LABEL_MOVIE_CATEGORY), movie_category) }
                     { config_field!(playlist, translate.t(LABEL_SERIES_CATEGORY), series_category) }
                     { config_field!(playlist, translate.t(LABEL_MUSIC_CATEGORY), music_category) }
                </Card>
        };
        let thumbnails_card = html! {
                <Card class="tp__config-view__card">
                    <h1>{translate.t(LABEL_THUMBNAILS)}</h1>
                    { config_field_bool!(thumbnails, translate.t(LABEL_ENABLED), enabled) }
                    { config_field!(thumbnails, translate.t(LABEL_WIDTH), width) }
                    { config_field!(thumbnails, translate.t(LABEL_HEIGHT), height) }
                </Card>
        };
        let metadata_tab = html! { <>{ metadata_card }{ read_existing_card }{ thumbnails_card }</> };
        (general, metadata_tab, playlist_card)
    };

    let render_edit_tabs = || {
        let general = html! {
            <>
             <div class="tp__library-config-view__header">
                { edit_field_bool!(form_state, translate.t(LABEL_ENABLED), enabled, LibraryConfigFormAction::Enabled) }
                <div class="tp__form-field tp__form-field__number">
                    <NumberInput
                        label={Some(translate.t(LABEL_MAX_RADIO_TRANSCODE))}
                        name="max_radio_transcodes"
                        field_id={Some(dto_field_id(&form_state.form, "max_radio_transcodes"))}
                        value={Some(i64::from(form_state.form.max_radio_transcodes))}
                        min_i64={Some(1)}
                        max_i64={Some(i64::from(u16::MAX))}
                        on_change={Callback::from({
                            let form_state = form_state.clone();
                            move |value: Option<i64>| {
                                form_state.dispatch(LibraryConfigFormAction::MaxRadioTranscodes(
                                    clamp_max_radio_transcodes(value),
                                ));
                            }
                        })}
                    />
                </div>
                { render_scan_directories_edit() }
             </div>
                 <Card class="tp__config-view__card">
                    { edit_field_list!(form_state, translate.t(LABEL_SUPPORTED_VOD_EXTENSIONS), supported_vod_extensions, LibraryConfigFormAction::SupportedVodExtensions, translate.t(LABEL_ADD_EXTENSION), "LIBRARY_CONFIG.SUPPORTED_VOD_EXTENSIONS") }
                    { edit_field_list!(form_state, translate.t(LABEL_SUPPORTED_AUDIO_EXTENSIONS), supported_audio_extensions, LibraryConfigFormAction::SupportedAudioExtensions, translate.t(LABEL_ADD_EXTENSION), "LIBRARY_CONFIG.SUPPORTED_AUDIO_EXTENSIONS") }
                </Card>
            </>
        };
        let metadata_card = html! {
                 <Card class="tp__config-view__card">
                    <h1>{translate.t(LABEL_METADATA)}</h1>
                    { edit_field_bool!(metadata_state, translate.t(LABEL_FALLBACK_TO_FILENAME), fallback_to_filename, LibraryMetadataConfigFormAction::FallbackToFilename) }
                    { config_field_child!(translate.t(LABEL_FORMATS), "LIBRARY_CONFIG.FORMATS", {
                        let metadata_state = metadata_state.clone();
                        let formats = metadata_state.form.formats.clone();
                        let format_chips = formats
                            .iter()
                            .map(|f| {
                                let metadata_state = metadata_state.clone();
                                let f = *f;
                                html! {
                                    <Chip label={format!("{f:?}")} removable={true} on_remove={Callback::from(move |_| {
                                        let mut updated = metadata_state.form.formats.clone();
                                        updated.retain(|&x| x != f);
                                        metadata_state.dispatch(LibraryMetadataConfigFormAction::Formats(updated));
                                    })} />
                                }
                            })
                            .collect::<Html>();
                        html! {
                            <div class="tp__config-view__tags">
                                 { format_chips }
                                 if !formats.contains(&LibraryMetadataFormat::Nfo) {
                                     <IconButton name="Add" icon="Add" hint={translate.t(LABEL_ADD_FORMAT)} onclick={Callback::from(move |_| {
                                         let mut updated = metadata_state.form.formats.clone();
                                         updated.push(LibraryMetadataFormat::Nfo);
                                         metadata_state.dispatch(LibraryMetadataConfigFormAction::Formats(updated));
                                     })} />
                                 }
                            </div>
                        }
                    }) }
                </Card>
        };
        let read_existing_card = html! {
                 <Card class="tp__config-view__card">
                    <h1>{translate.t(LABEL_READ_EXISTING)}</h1>
                    { edit_field_bool!(metadata_read_state, translate.t(LABEL_KODI), kodi, LibraryMetadataReadConfigFormAction::Kodi) }
                    { edit_field_bool!(metadata_read_state, translate.t(LABEL_JELLYFIN), jellyfin, LibraryMetadataReadConfigFormAction::Jellyfin) }
                    { edit_field_bool!(metadata_read_state, translate.t(LABEL_PLEX), plex, LibraryMetadataReadConfigFormAction::Plex) }
                </Card>
        };
        let playlist_card = html! {
                 <Card class="tp__config-view__card">
                    <h1>{translate.t(LABEL_PLAYLIST)}</h1>
                     { edit_field_text!(playlist_state, translate.t(LABEL_MOVIE_CATEGORY), movie_category, LibraryPlaylistConfigFormAction::MovieCategory) }
                     { edit_field_text!(playlist_state, translate.t(LABEL_SERIES_CATEGORY), series_category, LibraryPlaylistConfigFormAction::SeriesCategory) }
                     { edit_field_text!(playlist_state, translate.t(LABEL_MUSIC_CATEGORY), music_category, LibraryPlaylistConfigFormAction::MusicCategory) }
                 </Card>
        };
        let thumbnails_card = html! {
                 <Card class="tp__config-view__card">
                    <h1>{translate.t(LABEL_THUMBNAILS)}</h1>
                    { edit_field_bool!(thumbnail_state, translate.t(LABEL_ENABLED), enabled, ThumbnailConfigFormAction::Enabled) }
                    { edit_field_number_u32!(thumbnail_state, translate.t(LABEL_WIDTH), width, ThumbnailConfigFormAction::Width) }
                    { edit_field_number_u32!(thumbnail_state, translate.t(LABEL_HEIGHT), height, ThumbnailConfigFormAction::Height) }
                 </Card>
        };
        let metadata_tab = html! { <>{ metadata_card }{ read_existing_card }{ thumbnails_card }</> };
        (general, metadata_tab, playlist_card)
    };

    let (general, metadata_tab, playlist) =
        if *config_view_ctx.edit_mode { render_edit_tabs() } else { render_view_tabs() };
    let tabs = Rc::new(vec![
        ConfigTab { id: TAB_GENERAL, title_key: LABEL_TAB_GENERAL, icon: "VideoLibrary", children: general },
        ConfigTab { id: TAB_METADATA, title_key: LABEL_METADATA, icon: "Metadata", children: metadata_tab },
        ConfigTab { id: TAB_PLAYLIST, title_key: LABEL_PLAYLIST, icon: "Playlist", children: playlist },
    ]);

    html! {
        <div class="tp__library-config-view tp__config-view-page">
            <div class="tp__config-view-page__title">{translate.t(ConfigPage::Library.title_key())}</div>
            <ConfigTabs tabs={tabs} />
        </div>
    }
}

#[cfg(test)]
mod tests {
    use super::clamp_max_radio_transcodes;

    #[test]
    fn max_radio_transcodes_clamps_to_at_least_one() {
        assert_eq!(clamp_max_radio_transcodes(Some(0)), 1);
        assert_eq!(clamp_max_radio_transcodes(Some(-5)), 1);
        assert_eq!(clamp_max_radio_transcodes(Some(8)), 8);
        assert_eq!(clamp_max_radio_transcodes(Some(100_000)), u16::MAX);
        assert_eq!(clamp_max_radio_transcodes(None), shared::model::default_max_radio_transcodes());
    }
}
