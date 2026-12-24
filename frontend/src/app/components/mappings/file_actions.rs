//! Creates, renames and deletes the files of the mappings and templates pages, and moves an
//! entry to another file. Every dialog asks the server for a preview first, so a refused change
//! is explained before anything is written.

use super::{
    entry_move::move_entry,
    logic::{file_entry_names, text_for_disk},
};
use crate::{
    app::components::{
        input::Input, select::Select, selection_first_owned, CustomDialog, DropDownOption, DropDownSelection,
        TextButton,
    },
    config_field_child,
    hooks::use_service_context,
    i18n::use_translation,
    services::{ConfigFileChangeOutcome, ConfigFilesKind},
    utils::in_body,
};
use gloo_timers::callback::Timeout;
use shared::model::{ConfigFileChangeDto, ConfigFileDto};
use std::rc::Rc;
use wasm_bindgen_futures::spawn_local;
use yew::prelude::*;

/// Delay between the last input and the preview request.
const PREVIEW_DEBOUNCE_MS: u32 = 400;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FileAction {
    Create,
    Rename,
    MoveEntry,
    Delete,
}

impl FileAction {
    const fn title_key(self, kind: ConfigFilesKind) -> &'static str {
        match (self, kind) {
            (Self::Create, _) => "LABEL.CONFIG_FILE_NEW",
            (Self::Rename, _) => "LABEL.CONFIG_FILE_RENAME",
            (Self::Delete, _) => "LABEL.CONFIG_FILE_DELETE",
            (Self::MoveEntry, ConfigFilesKind::Mapping) => "LABEL.CONFIG_FILE_MOVE_MAPPING",
            (Self::MoveEntry, ConfigFilesKind::Template) => "LABEL.CONFIG_FILE_MOVE_TEMPLATE",
        }
    }

    const fn icon(self) -> &'static str {
        match self {
            Self::Create => "Add",
            Self::Rename => "Edit",
            Self::MoveEntry => "ArrowRight",
            Self::Delete => "Delete",
        }
    }

    const fn name(self) -> &'static str {
        match self {
            Self::Create => "config_file_new",
            Self::Rename => "config_file_rename",
            Self::MoveEntry => "config_file_move_entry",
            Self::Delete => "config_file_delete",
        }
    }
}

/// What the user chose in a dialog.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct ActionInput {
    /// Name of a new file, or the new name of the selected one.
    file_name: String,
    /// The mapping or template to move.
    entry: String,
    /// The file it moves to; empty for a new file.
    target: String,
}

/// Why no change can be sent yet.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum NotReady {
    /// Something is still to be filled in.
    Incomplete,
    /// The entry can not be cut out of the text safely.
    NotMovable,
}

/// The name with an extension the config directory loads.
fn complete_file_name(name: &str) -> String {
    let name = name.trim();
    if name.is_empty() || name.ends_with(".yml") || name.ends_with(".yaml") {
        name.to_string()
    } else {
        format!("{name}.yml")
    }
}

const fn empty_file_text(kind: ConfigFilesKind) -> &'static str {
    match kind {
        ConfigFilesKind::Mapping => "mappings:\n  mapping: []\n",
        ConfigFilesKind::Template => "templates: []\n",
    }
}

/// The text with the line ends the file had before.
fn with_line_ends(text: &str, before: &str) -> String { text_for_disk(text, before.contains("\r\n")) }

/// The changes of an action and the file that is shown after it.
fn plan_changes(
    kind: ConfigFilesKind,
    action: FileAction,
    selected: Option<&ConfigFileDto>,
    files: &[ConfigFileDto],
    input: &ActionInput,
) -> Result<(Vec<ConfigFileChangeDto>, Option<String>), NotReady> {
    let new_name = complete_file_name(&input.file_name);
    if action == FileAction::Create {
        if new_name.is_empty() {
            return Err(NotReady::Incomplete);
        }
        let text = empty_file_text(kind).to_string();
        return Ok((vec![ConfigFileChangeDto::Create { name: new_name.clone(), text }], Some(new_name)));
    }
    let file = selected.ok_or(NotReady::Incomplete)?;
    let (name, hash) = (file.name.clone(), file.hash.clone());
    match action {
        FileAction::Create | FileAction::Delete => Ok((vec![ConfigFileChangeDto::Delete { name, hash }], None)),
        FileAction::Rename => {
            if new_name.is_empty() || new_name == name {
                return Err(NotReady::Incomplete);
            }
            Ok((vec![ConfigFileChangeDto::Rename { name, to: new_name.clone(), hash }], Some(new_name)))
        }
        FileAction::MoveEntry => {
            if input.entry.is_empty() || (input.target.is_empty() && new_name.is_empty()) {
                return Err(NotReady::Incomplete);
            }
            let target = files.iter().find(|file| !input.target.is_empty() && file.name == input.target);
            let to_text = target.map_or("", |file| file.text.as_str());
            let moved = move_entry(kind, &file.text, to_text, &input.entry).ok_or(NotReady::NotMovable)?;
            let save = ConfigFileChangeDto::Save { name, text: with_line_ends(&moved.from_text, &file.text), hash };
            let (receive, shown) = match target {
                Some(target) => (
                    ConfigFileChangeDto::Save {
                        name: target.name.clone(),
                        text: with_line_ends(&moved.to_text, &target.text),
                        hash: target.hash.clone(),
                    },
                    target.name.clone(),
                ),
                None => (ConfigFileChangeDto::Create { name: new_name.clone(), text: moved.to_text }, new_name),
            };
            Ok((vec![save, receive], Some(shown)))
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Preview {
    Waiting,
    Checking,
    /// The file names in load order after the change.
    Ready(Vec<String>),
    Refused(String),
}

#[derive(Properties, Clone, PartialEq)]
struct FileActionDialogProps {
    kind: ConfigFilesKind,
    action: FileAction,
    files: Rc<Vec<ConfigFileDto>>,
    selected: Option<String>,
    on_close: Callback<()>,
    on_changed: Callback<(Vec<ConfigFileDto>, Option<String>)>,
}

#[component]
fn FileActionDialog(props: &FileActionDialogProps) -> Html {
    let translate = use_translation();
    let services = use_service_context();
    let (kind, action) = (props.kind, props.action);
    let selected = props.selected.as_ref().and_then(|name| props.files.iter().find(|file| file.name == *name)).cloned();
    let entries = selected.as_ref().map(|file| file_entry_names(kind, &file.text)).unwrap_or_default();
    let input = {
        let first_entry = entries.first().cloned().unwrap_or_default();
        let first_target =
            props.files.iter().find(|file| Some(&file.name) != props.selected.as_ref() && !file.unreadable);
        let first_target = first_target.map(|file| file.name.clone()).unwrap_or_default();
        let file_name =
            if action == FileAction::Rename { props.selected.clone().unwrap_or_default() } else { String::new() };
        use_state(move || ActionInput { file_name, entry: first_entry, target: first_target })
    };
    let preview = use_state(|| Preview::Waiting);
    let preview_seq = use_mut_ref(|| 0_u32);
    let busy = use_state(|| false);
    let busy_guard = use_mut_ref(|| false);

    let plan = plan_changes(kind, action, selected.as_ref(), &props.files, &input);

    // Only the answer for the newest input counts.
    {
        let preview = preview.clone();
        let preview_seq = preview_seq.clone();
        let not_movable = translate.t("MESSAGES.CONFIG_FILE_NOT_MOVABLE");
        let changes = plan.clone().map(|(changes, _)| changes);
        use_effect_with(changes, move |changes| {
            let seq = {
                let mut seq = preview_seq.borrow_mut();
                *seq = seq.wrapping_add(1);
                *seq
            };
            let timer = match changes {
                Err(NotReady::Incomplete) => {
                    preview.set(Preview::Waiting);
                    None
                }
                Err(NotReady::NotMovable) => {
                    preview.set(Preview::Refused(not_movable));
                    None
                }
                Ok(changes) => {
                    preview.set(Preview::Checking);
                    let changes = changes.clone();
                    Some(Timeout::new(PREVIEW_DEBOUNCE_MS, move || {
                        spawn_local(async move {
                            let result = match kind.change(changes, true).await {
                                Ok(ConfigFileChangeOutcome::Changed(files)) => {
                                    Preview::Ready(files.into_iter().map(|file| file.name).collect())
                                }
                                Ok(ConfigFileChangeOutcome::Refused(dto)) => Preview::Refused(dto.error),
                                Err(err) => Preview::Refused(err.to_string()),
                            };
                            if *preview_seq.borrow() == seq {
                                preview.set(result);
                            }
                        });
                    }))
                }
            };
            move || drop(timer)
        });
    }

    let on_name = {
        let input = input.clone();
        Callback::from(move |file_name: String| input.set(ActionInput { file_name, ..(*input).clone() }))
    };
    let on_entry = {
        let input = input.clone();
        Callback::from(move |(_, selection): (String, DropDownSelection)| {
            if let Some(entry) = selection_first_owned(selection) {
                input.set(ActionInput { entry, ..(*input).clone() });
            }
        })
    };
    let on_target = {
        let input = input.clone();
        Callback::from(move |(_, selection): (String, DropDownSelection)| {
            input.set(ActionInput { target: selection_first_owned(selection).unwrap_or_default(), ..(*input).clone() });
        })
    };
    let on_cancel = {
        let on_close = props.on_close.clone();
        Callback::from(move |_: String| on_close.emit(()))
    };
    let on_ok = {
        let (busy, busy_guard, preview) = (busy.clone(), busy_guard.clone(), preview.clone());
        let (preview_seq, services, plan) = (preview_seq.clone(), services.clone(), plan.clone());
        let (on_close, on_changed) = (props.on_close.clone(), props.on_changed.clone());
        let done = translate.t("MESSAGES.CONFIG_FILES_CHANGED");
        Callback::from(move |_: String| {
            let Ok((changes, shown)) = plan.clone() else { return };
            if std::mem::replace(&mut *busy_guard.borrow_mut(), true) {
                return;
            }
            busy.set(true);
            // A preview that is still on its way must not overwrite the answer of the change.
            let next_seq = preview_seq.borrow().wrapping_add(1);
            *preview_seq.borrow_mut() = next_seq;
            let (busy, busy_guard, preview, services) =
                (busy.clone(), busy_guard.clone(), preview.clone(), services.clone());
            let (on_close, on_changed, done) = (on_close.clone(), on_changed.clone(), done.clone());
            spawn_local(async move {
                let outcome = kind.change(changes, false).await;
                *busy_guard.borrow_mut() = false;
                match outcome {
                    Ok(ConfigFileChangeOutcome::Changed(files)) => {
                        services.toastr.success(done);
                        on_changed.emit((files, shown));
                        on_close.emit(());
                    }
                    Ok(ConfigFileChangeOutcome::Refused(dto)) => {
                        busy.set(false);
                        preview.set(Preview::Refused(dto.error));
                    }
                    Err(err) => {
                        busy.set(false);
                        preview.set(Preview::Refused(err.to_string()));
                    }
                }
            });
        })
    };
    let on_dialog_close = {
        let on_close = props.on_close.clone();
        let busy = busy.clone();
        Callback::from(move |()| {
            if !*busy {
                on_close.emit(());
            }
        })
    };

    let name_input = |label: &str| {
        html! {
            <Input name="config_file_name" field_id={Some("CONFIG_FILES.NAME".to_string())}
                label={Some(translate.t(label))} hint_key={Some("EXPLANATION.CONFIG_FILES.NAME".to_string())}
                value={input.file_name.clone()} on_change={Some(on_name.clone())}/>
        }
    };
    let body = match action {
        FileAction::Create => name_input("LABEL.CONFIG_FILE_NAME"),
        FileAction::Rename => name_input("LABEL.CONFIG_FILE_NEW_NAME"),
        FileAction::Delete => {
            let names = if entries.is_empty() { "-".to_string() } else { entries.join(", ") };
            html! {
                <p class="tp__mappings__dialog-text">
                    { translate.t("MESSAGES.CONFIG_FILE_CONFIRM_DELETE")
                        .replace("{file}", props.selected.as_deref().unwrap_or_default())
                        .replace("{names}", &names) }
                </p>
            }
        }
        FileAction::MoveEntry => {
            let option = |id: &str, text: String, current: &str| {
                DropDownOption::new(id, html! { <span>{ text }</span> }, id == current)
            };
            let entry_options: Vec<DropDownOption> =
                entries.iter().map(|entry| option(entry, entry.clone(), &input.entry)).collect();
            let mut target_options: Vec<DropDownOption> = props
                .files
                .iter()
                .filter(|file| Some(&file.name) != props.selected.as_ref() && !file.unreadable)
                .map(|file| option(&file.name, file.name.clone(), &input.target))
                .collect();
            target_options.push(option("", translate.t("LABEL.CONFIG_FILE_NEW"), &input.target));
            let entry_label = translate.t(match kind {
                ConfigFilesKind::Mapping => "LABEL.MAPPINGS_TEST_MAPPING",
                ConfigFilesKind::Template => "LABEL.CONFIG_FILE_TEMPLATE",
            });
            html! {
                <>
                    { config_field_child!(entry_label, "CONFIG_FILES.ENTRY", "EXPLANATION.CONFIG_FILES.ENTRY", {
                        html! { <Select name="config_file_entry" aria_label={Some(entry_label.clone())} options={Rc::new(entry_options)} on_select={on_entry.clone()}/> }
                    }) }
                    { config_field_child!(translate.t("LABEL.CONFIG_FILE_MOVE_TO"), "CONFIG_FILES.TARGET", "EXPLANATION.CONFIG_FILES.TARGET", {
                        html! { <Select name="config_file_target" aria_label={Some(translate.t("LABEL.CONFIG_FILE_MOVE_TO"))} options={Rc::new(target_options)} on_select={on_target.clone()}/> }
                    }) }
                    if input.target.is_empty() {
                        { name_input("LABEL.CONFIG_FILE_NAME") }
                    }
                </>
            }
        }
    };
    let status = match &*preview {
        Preview::Waiting => html! {},
        Preview::Checking => {
            html! { <p class="tp__mappings__status">{ translate.t("MESSAGES.MAPPINGS_CHECKING") }</p> }
        }
        Preview::Refused(message) => html! {
            <p class="tp__mappings__error" role="alert"><span class="tp__mappings__error-text">{ message.clone() }</span></p>
        },
        Preview::Ready(names) => html! {
            <div class="tp__mappings__order">
                <span class="tp__mappings__status">{ translate.t("LABEL.CONFIG_FILE_ORDER") }</span>
                <ol>{ for names.iter().map(|name| html! { <li key={name.clone()}>{ name.clone() }</li> }) }</ol>
            </div>
        },
    };
    let title = translate.t(action.title_key(kind));
    let ready = matches!(*preview, Preview::Ready(_)) && !*busy;
    let ok_caption = match action {
        FileAction::Create => "LABEL.CREATE",
        FileAction::Rename => "LABEL.RENAME",
        FileAction::MoveEntry => "LABEL.CONFIG_FILE_MOVE",
        FileAction::Delete => "LABEL.DELETE",
    };
    in_body(html! {
        <CustomDialog open=true modal=true class="tp__content-dialog tp__mappings__dialog" aria_label={Some(title.clone())}
            on_close={Some(on_dialog_close)}>
            <h2>{ title }</h2>
            <div class="tp__mappings__dialog-body">
                { body }
                { status }
            </div>
            <div class="tp__dialog__toolbar">
                <TextButton class="secondary" name="cancel" icon="Cancel" title={translate.t("LABEL.CANCEL")}
                    disabled={*busy} onclick={on_cancel}/>
                <TextButton class="primary" name="ok" icon="Ok" title={translate.t(ok_caption)}
                    disabled={!ready} onclick={on_ok}/>
            </div>
        </CustomDialog>
    })
}

#[derive(Properties, Clone, PartialEq)]
pub struct FileActionsProps {
    pub kind: ConfigFilesKind,
    pub files: Rc<Vec<ConfigFileDto>>,
    pub selected: Option<String>,
    /// Unsaved text blocks the actions; they work on the files on disk.
    pub dirty: bool,
    /// All files after a change, and the one to show.
    pub on_changed: Callback<(Vec<ConfigFileDto>, Option<String>)>,
}

#[component]
pub fn FileActions(props: &FileActionsProps) -> Html {
    let translate = use_translation();
    let open_action = use_state(|| None::<FileAction>);
    let has_entries = props
        .selected
        .as_ref()
        .and_then(|name| props.files.iter().find(|file| file.name == *name))
        .is_some_and(|file| !file.names.is_empty());
    let button = |action: FileAction, enabled: bool| {
        let open_action = open_action.clone();
        html! {
            <TextButton name={action.name()} icon={action.icon()}
                title={translate.t(action.title_key(props.kind))} disabled={props.dirty || !enabled}
                onclick={Callback::from(move |_: String| open_action.set(Some(action)))}/>
        }
    };
    let on_close = {
        let open_action = open_action.clone();
        Callback::from(move |()| open_action.set(None))
    };
    html! {
        <div class="tp__mappings__file-actions">
            { button(FileAction::Create, true) }
            { button(FileAction::Rename, props.selected.is_some()) }
            { button(FileAction::MoveEntry, has_entries) }
            { button(FileAction::Delete, props.selected.is_some()) }
            if props.dirty {
                <span class="tp__mappings__status">{ translate.t("MESSAGES.CONFIG_FILES_SAVE_FIRST") }</span>
            }
            if let Some(action) = *open_action {
                <FileActionDialog key={action.name()} kind={props.kind} action={action} files={Rc::clone(&props.files)}
                    selected={props.selected.clone()} on_close={on_close} on_changed={props.on_changed.clone()}/>
            }
        </div>
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn file(name: &str, text: &str) -> ConfigFileDto {
        ConfigFileDto {
            name: name.to_string(),
            text: text.to_string(),
            hash: format!("hash-{name}"),
            ..Default::default()
        }
    }

    fn input(file_name: &str, entry: &str, target: &str) -> ActionInput {
        ActionInput { file_name: file_name.to_string(), entry: entry.to_string(), target: target.to_string() }
    }

    const A: &str = "mappings:\n  mapping:\n    - id: one\n    - id: two\n";

    #[test]
    fn a_name_without_extension_gets_one() {
        assert_eq!(complete_file_name(" news "), "news.yml");
        assert_eq!(complete_file_name("sub/news.yaml"), "sub/news.yaml");
        assert_eq!(complete_file_name("  "), "");
    }

    #[test]
    fn a_rename_needs_another_name() {
        let files = [file("a.yml", A)];
        let plan = |name: &str| {
            plan_changes(ConfigFilesKind::Mapping, FileAction::Rename, files.first(), &files, &input(name, "", ""))
        };
        assert_eq!(plan("a"), Err(NotReady::Incomplete));
        assert_eq!(
            plan("10_a"),
            Ok((
                vec![ConfigFileChangeDto::Rename {
                    name: "a.yml".into(),
                    to: "10_a.yml".into(),
                    hash: "hash-a.yml".into()
                }],
                Some("10_a.yml".to_string())
            ))
        );
    }

    #[test]
    fn a_moved_entry_changes_both_files_in_one_request() {
        let files = [file("a.yml", A), file("b.yml", "mappings:\n  mapping:\n    - id: three\n")];
        let plan = |name: &str, target: &str| {
            plan_changes(
                ConfigFilesKind::Mapping,
                FileAction::MoveEntry,
                files.first(),
                &files,
                &input(name, "two", target),
            )
        };
        let source = ConfigFileChangeDto::Save {
            name: "a.yml".into(),
            text: "mappings:\n  mapping:\n    - id: one\n".into(),
            hash: "hash-a.yml".into(),
        };
        assert_eq!(
            plan("", "b.yml"),
            Ok((
                vec![
                    source.clone(),
                    ConfigFileChangeDto::Save {
                        name: "b.yml".into(),
                        text: "mappings:\n  mapping:\n    - id: three\n    - id: two\n".into(),
                        hash: "hash-b.yml".into()
                    }
                ],
                Some("b.yml".to_string())
            ))
        );
        assert_eq!(plan("", ""), Err(NotReady::Incomplete));
        assert_eq!(
            plan("c", ""),
            Ok((
                vec![
                    source,
                    ConfigFileChangeDto::Create {
                        name: "c.yml".into(),
                        text: "mappings:\n  mapping:\n    - id: two\n".into()
                    }
                ],
                Some("c.yml".to_string())
            ))
        );
    }

    #[test]
    fn a_moved_entry_keeps_the_line_ends_of_each_file() {
        let files = [file("a.yml", &A.replace('\n', "\r\n")), file("b.yml", "mappings:\n  mapping: []\n")];
        let (changes, _) = plan_changes(
            ConfigFilesKind::Mapping,
            FileAction::MoveEntry,
            files.first(),
            &files,
            &input("", "two", "b.yml"),
        )
        .expect("changes");
        let texts: Vec<&str> = changes
            .iter()
            .filter_map(|change| match change {
                ConfigFileChangeDto::Save { text, .. } => Some(text.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(texts, ["mappings:\r\n  mapping:\r\n    - id: one\r\n", "mappings:\n  mapping:\n    - id: two\n"]);
    }

    #[test]
    fn a_flow_style_file_is_reported_as_not_movable() {
        let files = [file("a.yml", "mappings: {mapping: [{id: two}]}\n")];
        assert_eq!(
            plan_changes(
                ConfigFilesKind::Mapping,
                FileAction::MoveEntry,
                files.first(),
                &files,
                &input("c", "two", "")
            ),
            Err(NotReady::NotMovable)
        );
    }
}
