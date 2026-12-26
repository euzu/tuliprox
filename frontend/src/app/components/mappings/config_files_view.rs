//! The shared config file page behind "Mappings" and "Templates": pick a file, edit its text,
//! check it while typing and save it. Saving is hash-guarded by the server; a change elsewhere
//! is offered as reload or keep editing.

use super::{
    file_actions::FileActions,
    logic::{
        apply_save, draft_replaced_on_load, draft_survives_load, edit_action, error_position, focus_position,
        is_current_answer, is_current_test_run, is_dirty, mapping_ids_in_text, marked_line, next_seq, parse_test_limit,
        retain_saved_check, save_enabled, save_still_current, select_after_load, selected_or_first,
        should_check_on_show, should_refresh_after_save, test_result_outdated, text_for_disk, text_for_editor,
        update_saved_file, CheckState, EditAction, ErrorPosition, TestRunFinished,
    },
    text_editor::{CursorTarget, TextEditor},
};
use crate::{
    app::components::{
        define_table_columns, input::Input, select::Select, selection_first_owned, ConfirmDialog, DropDownOption,
        DropDownSelection, LoadingIndicator, NoContent, PageHeader, SplitPane, Table, TableDefinition, TextButton,
    },
    config_field_child,
    hooks::{use_service_context, use_unsaved_changes_guard},
    i18n::use_translation,
    model::{DialogResult, EventMessage},
    services::{ConfigFileCheckOutcome, ConfigFileSaveOutcome, ConfigFilesKind, MappingTestOutcome},
    utils::in_body,
};
use gloo_timers::callback::Timeout;
use shared::model::{permission::Permission, ConfigFileDto, ConfigFileErrorDto, MappingTestChannelDto};
use std::{
    cell::{Cell, RefCell},
    rc::Rc,
};
use wasm_bindgen_futures::spawn_local;
use yew::prelude::*;

/// Delay between the last keystroke and the background check.
const CHECK_DEBOUNCE_MS: u32 = 800;

define_table_columns! {
    enum TestRunColumn {
        Channel => ("mapping-test-channel", "LABEL.NAME") { can_hide: false },
        Group => ("mapping-test-group", "LABEL.GROUP"),
        Changes => ("mapping-test-changes", "LABEL.MAPPINGS_TEST_CHANGES"),
        Added => ("mapping-test-added", "LABEL.MAPPINGS_TEST_ADDED"),
        Rules => ("mapping-test-rules", "LABEL.MAPPINGS_TEST_RULES"),
        Diagnostics => ("mapping-test-diagnostics", "LABEL.MAPPINGS_TEST_DIAGNOSTICS"),
    }
}

/// The text of the selected file: what is on disk, its hash, and the edited text.
#[derive(Debug, Clone, PartialEq, Eq)]
struct FileDraft {
    name: String,
    saved_text: String,
    saved_hash: String,
    /// The last check result of `saved_text` itself; the file on disk can be broken.
    saved_check: CheckState,
    text: String,
    /// The file has Windows line ends. The browser editor drops them, so saving puts them back.
    crlf: bool,
    /// The file is no valid UTF-8 text and can only be repaired on disk.
    unreadable: bool,
}

impl FileDraft {
    fn from_file(file: &ConfigFileDto) -> Self {
        Self {
            name: file.name.clone(),
            saved_text: text_for_editor(&file.text),
            saved_hash: file.hash.clone(),
            saved_check: CheckState::Idle,
            text: text_for_editor(&file.text),
            crlf: file.text.contains("\r\n"),
            unreadable: file.unreadable,
        }
    }

    fn dirty(&self) -> bool { is_dirty(&self.text, &self.saved_text) }

    fn without_edits(&self) -> Self { Self { text: self.saved_text.clone(), ..self.clone() } }
}

/// The editor text of `file` after a reload.
fn draft_after_load(files: &[ConfigFileDto], current: Option<&str>) -> Option<FileDraft> {
    let names: Vec<&str> = files.iter().map(|file| file.name.as_str()).collect();
    let name = select_after_load(&names, current)?;
    files.iter().find(|file| file.name == name).map(FileDraft::from_file)
}

type DraftRef = Rc<RefCell<Option<Rc<FileDraft>>>>;

/// Stores a new draft in the ref and the state together. Only this helper changes the draft;
/// callbacks, timers and async blocks read the ref, never a captured state handle.
fn store_draft(draft_ref: &DraftRef, draft: &UseStateHandle<Option<Rc<FileDraft>>>, value: Option<Rc<FileDraft>>) {
    *draft_ref.borrow_mut() = value.clone();
    draft.set(value);
}

fn store_files(
    files_ref: &Rc<RefCell<Option<Rc<Vec<ConfigFileDto>>>>>,
    files: &UseStateHandle<Option<Rc<Vec<ConfigFileDto>>>>,
    value: Option<Rc<Vec<ConfigFileDto>>>,
) {
    *files_ref.borrow_mut() = value.clone();
    files.set(value);
}

fn store_check(check_ref: &Rc<RefCell<CheckState>>, check: &UseStateHandle<CheckState>, value: CheckState) {
    *check_ref.borrow_mut() = value.clone();
    check.set(value);
}

fn store_conflict(
    conflict_ref: &Rc<RefCell<Option<Rc<ConfigFileErrorDto>>>>,
    conflict: &UseStateHandle<Option<Rc<ConfigFileErrorDto>>>,
    value: Option<Rc<ConfigFileErrorDto>>,
) {
    *conflict_ref.borrow_mut() = value.clone();
    conflict.set(value);
}

fn store_pending(
    pending_ref: &Rc<RefCell<Option<String>>>,
    pending: &UseStateHandle<Option<String>>,
    value: Option<String>,
) {
    *pending_ref.borrow_mut() = value.clone();
    pending.set(value);
}

/// Raises the load tick in the ref counter and the state together.
fn bump_load_tick(tick_ref: &Rc<RefCell<u32>>, tick: &UseStateHandle<u32>) {
    let next = tick_ref.borrow().wrapping_add(1);
    *tick_ref.borrow_mut() = next;
    tick.set(next);
}

fn raise_seq(latest_seq: &Rc<RefCell<u64>>) -> u64 {
    let mut seq = latest_seq.borrow_mut();
    *seq = next_seq(*seq);
    *seq
}

/// Cancels the pending check timer and raises the check sequence, so an answer for an older
/// text or file can no longer change the state.
fn cancel_pending_check(timer: &Rc<RefCell<Option<Timeout>>>, latest_seq: &Rc<RefCell<u64>>) {
    *timer.borrow_mut() = None;
    raise_seq(latest_seq);
}

#[derive(Properties, Clone, PartialEq, Debug)]
pub struct ConfigFilesViewProps {
    pub kind: ConfigFilesKind,
}

#[component]
pub fn ConfigFilesView(props: &ConfigFilesViewProps) -> Html {
    let kind = props.kind;
    let services = use_service_context();
    let translate = use_translation();
    let can_write = services.auth.has_permission(Permission::ConfigWrite);
    let files = use_state(|| None::<Rc<Vec<ConfigFileDto>>>);
    let draft = use_state(|| None::<Rc<FileDraft>>);
    let check = use_state(|| CheckState::Idle);
    let conflict = use_state(|| None::<Rc<ConfigFileErrorDto>>);
    let dismissed_conflict = use_state(|| None::<Option<String>>);
    let external_hint = use_state(|| false);
    let load_error = use_state(|| None::<String>);
    let pending_switch = use_state(|| None::<String>);
    let cursor = use_state(|| None::<CursorTarget>);
    let saving = use_state(|| false);
    let save_guard = use_mut_ref(|| false);
    let load_tick = use_state(|| 0_u32);
    let latest_seq = use_mut_ref(|| 0_u64);
    let cursor_seq = use_mut_ref(|| 0_u32);
    let check_timer = use_mut_ref(|| None::<Timeout>);
    // Mirrors of the state handles that callbacks, timers and async blocks read or write.
    // A captured state handle keeps the value of its render, a ref always shows the latest.
    let draft_ref = use_mut_ref(|| None::<Rc<FileDraft>>);
    let files_ref = use_mut_ref(|| None::<Rc<Vec<ConfigFileDto>>>);
    let check_ref = use_mut_ref(|| CheckState::Idle);
    let conflict_ref = use_mut_ref(|| None::<Rc<ConfigFileErrorDto>>);
    let pending_ref = use_mut_ref(|| None::<String>);
    let load_tick_ref = use_mut_ref(|| 0_u32);
    // Test run panel state (mappings page only). The finished result keeps
    // the text it ran on, so typing only marks it outdated.
    let test_mapping_id = use_state(String::new);
    let test_input = use_state(String::new);
    let test_search = use_state(String::new);
    let test_limit = use_state(|| "20".to_string());
    let test_running = use_state(|| false);
    let test_result = use_state(|| None::<Rc<TestRunFinished>>);
    let test_error = use_state(|| None::<String>);
    let latest_test_seq = use_mut_ref(|| 0_u64);

    let test_table_definition = {
        let translate = translate.clone();
        use_memo((*test_result).clone(), move |finished| {
            let render_header_cell = {
                let translate = translate.clone();
                Callback::<usize, Html>::from(move |index| match TestRunColumn::from_index(index) {
                    Some(column) => html! { { translate.t(column.header_label()) } },
                    None => html! {},
                })
            };
            let render_data_cell = {
                let translate = translate.clone();
                Callback::<(usize, usize, Rc<MappingTestChannelDto>), Html>::from(
                    move |(_, col, channel): (usize, usize, Rc<MappingTestChannelDto>)| match TestRunColumn::from_index(
                        col,
                    ) {
                        Some(TestRunColumn::Channel) => {
                            html! { <span class="tp__mappings__test-cell" title={channel.name.clone()}>{ &channel.name }</span> }
                        }
                        Some(TestRunColumn::Group) => {
                            html! { <span class="tp__mappings__test-cell" title={channel.group.clone()}>{ &channel.group }</span> }
                        }
                        Some(TestRunColumn::Changes) => {
                            if channel.changed_fields.is_empty() {
                                html! { <span class="tp__mappings__test-muted">{ translate.t("LABEL.MAPPINGS_TEST_NO_CHANGES") }</span> }
                            } else {
                                html! {
                                    <span>
                                        { for channel.changed_fields.iter().map(|changed| {
                                            let values = if changed.old_value.is_empty() && changed.new_value.is_empty() {
                                                html! { <span class="tp__mappings__test-muted">{ translate.t("LABEL.MAPPINGS_TEST_CHANGED") }</span> }
                                            } else {
                                                html! {
                                                    <span>
                                                        <span class="tp__mappings__test-old">{ &changed.old_value }</span>
                                                        <span class="tp__mappings__test-arrow">{" -> "}</span>
                                                        <span class="tp__mappings__test-new">{ &changed.new_value }</span>
                                                    </span>
                                                }
                                            };
                                            html! {
                                                <span class="tp__mappings__test-change">
                                                    <span class="tp__mappings__test-field">{ format!("{}: ", changed.field) }</span>
                                                    { values }
                                                </span>
                                            }
                                        }) }
                                    </span>
                                }
                            }
                        }
                        Some(TestRunColumn::Added) => {
                            html! {
                                <span>
                                    { for channel.added_channels.iter().map(|added| {
                                        html! { <span class="tp__mappings__test-change">{ format!("{} ({})", added.name, added.group) }</span> }
                                    }) }
                                </span>
                            }
                        }
                        Some(TestRunColumn::Rules) => html! { { channel.matched_rules } },
                        Some(TestRunColumn::Diagnostics) => {
                            html! {
                                <span>
                                    { for channel.diagnostics.iter().map(|diagnostic| {
                                        html! { <span class="tp__mappings__test-change">{ diagnostic }</span> }
                                    }) }
                                </span>
                            }
                        }
                        None => html! {},
                    },
                )
            };
            let rows: Vec<Rc<MappingTestChannelDto>> = finished
                .as_ref()
                .map_or_else(Vec::new, |done| done.result.channels.iter().cloned().map(Rc::new).collect());
            Rc::new(TableDefinition::<MappingTestChannelDto> {
                table_id: "mappings.test_run".into(),
                columns: Rc::new(TestRunColumn::columns()),
                row_key: Callback::from(|(index, channel): (usize, Rc<MappingTestChannelDto>)| {
                    format!("{index}-{}-{}", channel.name, channel.group).into()
                }),
                items: if rows.is_empty() { None } else { Some(Rc::new(rows)) },
                on_sort: Callback::<Option<(usize, shared::model::SortOrder)>, ()>::from(move |_| {}),
                render_header_cell,
                render_data_cell,
            })
        })
    };

    let current_dirty = draft.as_ref().is_some_and(|draft| draft.dirty());
    use_unsaved_changes_guard(current_dirty);

    // The debounced check of the current text. The timer is replaced on every keystroke, and a
    // late answer applies only when it still belongs to the text on screen.
    let schedule_check = {
        let draft = draft.clone();
        let draft_ref = draft_ref.clone();
        let check = check.clone();
        let check_ref = check_ref.clone();
        let conflict = conflict.clone();
        let conflict_ref = conflict_ref.clone();
        let latest_seq = latest_seq.clone();
        let timer = check_timer.clone();
        let services = services.clone();
        Callback::from(move |(checked, seq): (Rc<FileDraft>, u64)| {
            let (draft, draft_ref, check, check_ref, conflict, conflict_ref, latest_seq, services) = (
                draft.clone(),
                draft_ref.clone(),
                check.clone(),
                check_ref.clone(),
                conflict.clone(),
                conflict_ref.clone(),
                latest_seq.clone(),
                services.clone(),
            );
            *timer.borrow_mut() = Some(Timeout::new(CHECK_DEBOUNCE_MS, move || {
                spawn_local(async move {
                    let FileDraft { name, text, saved_hash, crlf, .. } = &*checked;
                    let outcome = kind.check(name, &text_for_disk(text, *crlf), Some(saved_hash)).await;
                    let Some(now) = draft_ref.borrow().clone() else { return };
                    if !is_current_answer(
                        seq,
                        *latest_seq.borrow(),
                        name,
                        &now.name,
                        text,
                        &now.text,
                        saved_hash,
                        &now.saved_hash,
                    ) {
                        return;
                    }
                    let new_check = match outcome {
                        Ok(ConfigFileCheckOutcome::Valid) => CheckState::Valid,
                        Ok(ConfigFileCheckOutcome::Invalid(dto)) => CheckState::Invalid(dto),
                        Ok(ConfigFileCheckOutcome::Conflict(dto)) => {
                            store_conflict(&conflict_ref, &conflict, Some(Rc::new(dto.clone())));
                            CheckState::Conflict(dto)
                        }
                        Err(err) => {
                            services.toastr.error(err.to_string());
                            CheckState::Idle
                        }
                    };
                    // An answer for the saved text itself becomes its retained result, so
                    // editing back to it restores this answer instead of assuming valid.
                    let retained = retain_saved_check(&now.saved_check, text, &now.saved_text, &new_check);
                    if retained != now.saved_check {
                        let mut next = (*now).clone();
                        next.saved_check = retained;
                        store_draft(&draft_ref, &draft, Some(Rc::new(next)));
                    }
                    store_check(&check_ref, &check, new_check);
                });
            }));
        })
    };

    // Load the files; only the newest request may apply, and unsaved text is never replaced.
    {
        let files = files.clone();
        let draft = draft.clone();
        let check = check.clone();
        let conflict = conflict.clone();
        let dismissed = dismissed_conflict.clone();
        let hint = external_hint.clone();
        let load_error = load_error.clone();
        let files_ref = files_ref.clone();
        let draft_ref = draft_ref.clone();
        let check_ref = check_ref.clone();
        let conflict_ref = conflict_ref.clone();
        let timer = check_timer.clone();
        let latest_seq = latest_seq.clone();
        let services = services.clone();
        let schedule_check = schedule_check.clone();
        let save_guard = save_guard.clone();
        let latest_test_seq = latest_test_seq.clone();
        let test_result = test_result.clone();
        let test_error = test_error.clone();
        let test_running = test_running.clone();
        use_effect_with(*load_tick, move |_| {
            let outdated = Rc::new(Cell::new(false));
            let is_outdated = Rc::clone(&outdated);
            spawn_local(async move {
                match kind.list_files().await {
                    Ok(found) => {
                        if is_outdated.get() {
                            return;
                        }
                        load_error.set(None);
                        let saving = *save_guard.borrow();
                        let current_draft = draft_ref.borrow().clone();
                        if current_draft
                            .as_ref()
                            .is_some_and(|draft| draft_survives_load(&draft.text, &draft.saved_text, saving))
                        {
                            if saving {
                                // The save updates the draft and reloads again when it lands.
                                return;
                            }
                            let Some(kept) = current_draft else { return };
                            // The own save is reported as a change too. Only another content is worth a hint.
                            let same = found.iter().any(|file| file.name == kept.name && file.hash == kept.saved_hash);
                            hint.set(!same);
                            if same {
                                store_files(&files_ref, &files, Some(Rc::new(found)));
                            }
                            return;
                        }
                        cancel_pending_check(&timer, &latest_seq);
                        let current = draft_ref.borrow().as_ref().map(|draft| draft.name.clone());
                        let next_draft = draft_after_load(&found, current.as_deref()).map(Rc::new);
                        // A replaced draft (renamed or removed file) drops the test panel with its late answer.
                        if draft_replaced_on_load(
                            current.as_deref(),
                            next_draft.as_ref().map(|draft| draft.name.as_str()),
                        ) {
                            raise_seq(&latest_test_seq);
                            test_result.set(None);
                            test_error.set(None);
                            test_running.set(false);
                        }
                        store_draft(&draft_ref, &draft, next_draft.clone());
                        store_files(&files_ref, &files, Some(Rc::new(found)));
                        store_check(&check_ref, &check, CheckState::Idle);
                        store_conflict(&conflict_ref, &conflict, None);
                        dismissed.set(None);
                        hint.set(false);
                        if let Some(shown_draft) = next_draft {
                            if should_check_on_show(can_write, &shown_draft.text, shown_draft.unreadable) {
                                let seq = raise_seq(&latest_seq);
                                store_check(&check_ref, &check, CheckState::Checking);
                                schedule_check.emit((shown_draft, seq));
                            }
                        }
                    }
                    Err(err) => {
                        if !is_outdated.get() {
                            let message = err.to_string();
                            load_error.set(Some(message.clone()));
                            // Only a later reload failure needs the toast; the first load
                            // shows the error with its Retry button in place of the editor.
                            if files_ref.borrow().is_some() {
                                services.toastr.error(message);
                            }
                        }
                    }
                }
            });
            move || outdated.set(true)
        });
    }

    // Read the files again after every change. Unsaved text stays, see above.
    {
        let load_tick = load_tick.clone();
        let load_tick_ref = load_tick_ref.clone();
        let events = services.event.clone();
        let config_type = kind.config_type();
        use_effect_with((), move |()| {
            let subscription = events.subscribe(move |message| {
                if message == EventMessage::ConfigChange(config_type) {
                    bump_load_tick(&load_tick_ref, &load_tick);
                }
            });
            move || events.unsubscribe(subscription)
        });
    }

    let on_text_change = {
        let draft = draft.clone();
        let draft_ref = draft_ref.clone();
        let check = check.clone();
        let check_ref = check_ref.clone();
        let latest_seq = latest_seq.clone();
        let timer = check_timer.clone();
        let schedule_check = schedule_check.clone();
        Callback::from(move |text: String| {
            if !can_write {
                return;
            }
            let Some(current) = draft_ref.borrow().clone() else { return };
            if text == current.text || current.unreadable {
                return;
            }
            let mut next = (*current).clone();
            next.text = text.clone();
            let next = Rc::new(next);
            store_draft(&draft_ref, &draft, Some(Rc::clone(&next)));
            match edit_action(&text, &current.saved_text, &current.saved_check) {
                EditAction::RestoreSavedCheck => {
                    cancel_pending_check(&timer, &latest_seq);
                    store_check(&check_ref, &check, current.saved_check.clone());
                }
                EditAction::ScheduleCheck => {
                    let seq = raise_seq(&latest_seq);
                    store_check(&check_ref, &check, CheckState::Checking);
                    schedule_check.emit((next, seq));
                }
            }
        })
    };

    let select_file = {
        let files_ref = files_ref.clone();
        let draft = draft.clone();
        let draft_ref = draft_ref.clone();
        let check = check.clone();
        let check_ref = check_ref.clone();
        let conflict = conflict.clone();
        let conflict_ref = conflict_ref.clone();
        let dismissed = dismissed_conflict.clone();
        let hint = external_hint.clone();
        let cursor = cursor.clone();
        let timer = check_timer.clone();
        let latest_seq = latest_seq.clone();
        let schedule_check = schedule_check.clone();
        let latest_test_seq = latest_test_seq.clone();
        let test_result = test_result.clone();
        let test_error = test_error.clone();
        let test_running = test_running.clone();
        Callback::from(move |name: String| {
            let Some(found) = files_ref.borrow().clone() else { return };
            let Some(file) = found.iter().find(|file| file.name == name) else { return };
            cancel_pending_check(&timer, &latest_seq);
            // A test result belongs to the file it ran on; switching drops it and its late answer.
            raise_seq(&latest_test_seq);
            test_result.set(None);
            test_error.set(None);
            test_running.set(false);
            let next_draft = Rc::new(FileDraft::from_file(file));
            store_draft(&draft_ref, &draft, Some(Rc::clone(&next_draft)));
            store_check(&check_ref, &check, CheckState::Idle);
            store_conflict(&conflict_ref, &conflict, None);
            dismissed.set(None);
            hint.set(false);
            cursor.set(None);
            if should_check_on_show(can_write, &next_draft.text, next_draft.unreadable) {
                let seq = raise_seq(&latest_seq);
                store_check(&check_ref, &check, CheckState::Checking);
                schedule_check.emit((next_draft, seq));
            }
        })
    };

    let on_select_file = {
        let draft_ref = draft_ref.clone();
        let pending = pending_switch.clone();
        let pending_ref = pending_ref.clone();
        let select_file = select_file.clone();
        Callback::from(move |name: String| {
            let Some(current) = draft_ref.borrow().clone() else {
                select_file.emit(name);
                return;
            };
            if current.name == name {
                return;
            }
            if current.dirty() {
                store_pending(&pending_ref, &pending, Some(name));
            } else {
                select_file.emit(name);
            }
        })
    };

    let on_switch_confirm = {
        let pending = pending_switch.clone();
        let pending_ref = pending_ref.clone();
        let select_file = select_file.clone();
        Callback::from(move |result: DialogResult| {
            let name = pending_ref.borrow().clone();
            store_pending(&pending_ref, &pending, None);
            if result == DialogResult::Ok {
                if let Some(name) = name {
                    select_file.emit(name);
                }
            }
        })
    };

    let on_files_changed = {
        let files = files.clone();
        let files_ref = files_ref.clone();
        let select_file = select_file.clone();
        let load_tick = load_tick.clone();
        let load_tick_ref = load_tick_ref.clone();
        Callback::from(move |(changed, shown): (Vec<ConfigFileDto>, Option<String>)| {
            let shown = shown.or_else(|| changed.first().map(|file| file.name.clone()));
            store_files(&files_ref, &files, Some(Rc::new(changed)));
            if let Some(name) = shown {
                select_file.emit(name);
            }
            // A list requested before the change still has the old files; only a newer one may apply.
            bump_load_tick(&load_tick_ref, &load_tick);
        })
    };

    // Throws the draft away and reads the files from disk again.
    let reload_files = {
        let draft = draft.clone();
        let draft_ref = draft_ref.clone();
        let conflict = conflict.clone();
        let conflict_ref = conflict_ref.clone();
        let dismissed = dismissed_conflict.clone();
        let hint = external_hint.clone();
        let check = check.clone();
        let check_ref = check_ref.clone();
        let load_tick = load_tick.clone();
        let load_tick_ref = load_tick_ref.clone();
        let timer = check_timer.clone();
        let latest_seq = latest_seq.clone();
        let latest_test_seq = latest_test_seq.clone();
        let test_result = test_result.clone();
        let test_error = test_error.clone();
        let test_running = test_running.clone();
        Callback::from(move |_: String| {
            cancel_pending_check(&timer, &latest_seq);
            raise_seq(&latest_test_seq);
            test_result.set(None);
            test_error.set(None);
            test_running.set(false);
            // The file stays selected, and its last known text stays on screen when the request fails.
            let kept = draft_ref.borrow().clone();
            store_draft(&draft_ref, &draft, kept.map(|draft| Rc::new(draft.without_edits())));
            store_conflict(&conflict_ref, &conflict, None);
            dismissed.set(None);
            hint.set(false);
            store_check(&check_ref, &check, CheckState::Idle);
            bump_load_tick(&load_tick_ref, &load_tick);
        })
    };

    let on_retry_load = {
        let load_error = load_error.clone();
        let load_tick = load_tick.clone();
        let load_tick_ref = load_tick_ref.clone();
        Callback::from(move |_: String| {
            load_error.set(None);
            bump_load_tick(&load_tick_ref, &load_tick);
        })
    };

    let on_conflict_confirm = {
        let conflict_ref = conflict_ref.clone();
        let dismissed = dismissed_conflict.clone();
        let reload_files = reload_files.clone();
        Callback::from(move |result: DialogResult| match result {
            DialogResult::Ok => reload_files.emit(String::new()),
            DialogResult::Cancel => {
                dismissed.set(Some(conflict_ref.borrow().as_ref().and_then(|dto| dto.hash.clone())));
            }
        })
    };

    let on_test_mapping_select = {
        let selected = test_mapping_id.clone();
        Callback::from(move |(_name, selections): (String, DropDownSelection)| {
            if let Some(id) = selection_first_owned(selections) {
                selected.set(id);
            }
        })
    };
    let on_test_input_select = {
        let selected = test_input.clone();
        Callback::from(move |(_name, selections): (String, DropDownSelection)| {
            if let Some(id) = selection_first_owned(selections) {
                selected.set(id);
            }
        })
    };
    let on_test_search_change = {
        let search = test_search.clone();
        Callback::from(move |value: String| search.set(value))
    };
    let on_test_limit_change = {
        let limit = test_limit.clone();
        Callback::from(move |value: String| limit.set(value))
    };

    // Starts one test run for the shown text. The answer applies only while
    // it is still the newest run; a later run or a file switch drops it.
    let on_run_test = {
        let draft_ref = draft_ref.clone();
        let test_mapping_id = test_mapping_id.clone();
        let test_input = test_input.clone();
        let test_search = test_search.clone();
        let test_limit = test_limit.clone();
        let test_running = test_running.clone();
        let test_result = test_result.clone();
        let test_error = test_error.clone();
        let latest_test_seq = latest_test_seq.clone();
        let services = services.clone();
        Callback::from(move |_: String| {
            if *test_running {
                return;
            }
            let Some(current) = draft_ref.borrow().clone() else { return };
            if current.unreadable {
                return;
            }
            let ids = mapping_ids_in_text(&current.text);
            let Some(mapping_id) = selected_or_first(&ids, &test_mapping_id).map(str::to_string) else { return };
            let input_names: Vec<String> =
                services.config.server_config.borrow().as_ref().map_or_else(Vec::new, |config| {
                    config.sources.inputs.iter().map(|input| input.name.to_string()).collect()
                });
            let Some(input_name) = selected_or_first(&input_names, &test_input).map(str::to_string) else { return };
            let seq = raise_seq(&latest_test_seq);
            test_running.set(true);
            test_error.set(None);
            let (latest_test_seq, test_running, test_result, test_error) =
                (latest_test_seq.clone(), test_running.clone(), test_result.clone(), test_error.clone());
            let (file_name, editor_text, crlf) = (current.name.clone(), current.text.clone(), current.crlf);
            let search = (*test_search).clone();
            let limit = parse_test_limit(&test_limit);
            spawn_local(async move {
                let disk_text = text_for_disk(&editor_text, crlf);
                let outcome = ConfigFilesKind::Mapping
                    .test_run(&file_name, &disk_text, &mapping_id, &input_name, Some(&search), Some(limit))
                    .await;
                if !is_current_test_run(seq, *latest_test_seq.borrow()) {
                    return;
                }
                test_running.set(false);
                match outcome {
                    Ok(MappingTestOutcome::Finished(result)) => {
                        test_result.set(Some(Rc::new(TestRunFinished { result, text: editor_text, file_name })));
                    }
                    Ok(MappingTestOutcome::Invalid(dto)) => test_error.set(Some(dto.error)),
                    Ok(MappingTestOutcome::Busy(message)) => test_error.set(Some(message)),
                    Err(err) => test_error.set(Some(err.to_string())),
                }
            });
        })
    };

    let on_save = {
        let draft = draft.clone();
        let draft_ref = draft_ref.clone();
        let files = files.clone();
        let files_ref = files_ref.clone();
        let check = check.clone();
        let check_ref = check_ref.clone();
        let conflict = conflict.clone();
        let conflict_ref = conflict_ref.clone();
        let dismissed = dismissed_conflict.clone();
        let hint = external_hint.clone();
        let saving = saving.clone();
        let guard = save_guard.clone();
        let latest_seq = latest_seq.clone();
        let timer = check_timer.clone();
        let load_tick = load_tick.clone();
        let load_tick_ref = load_tick_ref.clone();
        let schedule_check = schedule_check.clone();
        let services = services.clone();
        let translate = translate.clone();
        Callback::from(move |_: String| {
            // The guard flips synchronously, so a second click cannot send a second request.
            if std::mem::replace(&mut *guard.borrow_mut(), true) {
                return;
            }
            let Some(current) = draft_ref.borrow().clone() else {
                *guard.borrow_mut() = false;
                return;
            };
            cancel_pending_check(&timer, &latest_seq);
            saving.set(true);
            let (name, text, hash) = (current.name.clone(), current.text.clone(), current.saved_hash.clone());
            let (
                draft,
                draft_ref,
                files,
                files_ref,
                check,
                check_ref,
                conflict,
                conflict_ref,
                dismissed,
                hint,
                saving,
                guard,
                latest_seq,
                load_tick,
                load_tick_ref,
                schedule_check,
                services,
                translate,
            ) = (
                draft.clone(),
                draft_ref.clone(),
                files.clone(),
                files_ref.clone(),
                check.clone(),
                check_ref.clone(),
                conflict.clone(),
                conflict_ref.clone(),
                dismissed.clone(),
                hint.clone(),
                saving.clone(),
                guard.clone(),
                latest_seq.clone(),
                load_tick.clone(),
                load_tick_ref.clone(),
                schedule_check.clone(),
                services.clone(),
                translate.clone(),
            );
            spawn_local(async move {
                let disk_text = text_for_disk(&text, current.crlf);
                let outcome = kind.save(&name, &disk_text, &hash).await;
                *guard.borrow_mut() = false;
                saving.set(false);
                // Taken before the `if let`, which would hold the borrow for its whole block.
                let known_files = files_ref.borrow().clone();
                if let (Ok(ConfigFileSaveOutcome::Saved(saved)), Some(found)) = (&outcome, known_files) {
                    let mut updated = (*found).clone();
                    if update_saved_file(&mut updated, &name, &disk_text, &saved.hash) {
                        store_files(&files_ref, &files, Some(Rc::new(updated)));
                    }
                }
                // Every settled save refreshes the list. A list requested before the save still
                // has the old text; only a newer one may apply.
                if should_refresh_after_save(&outcome) {
                    bump_load_tick(&load_tick_ref, &load_tick);
                }
                let Some(now) = draft_ref.borrow().clone() else { return };
                if now.name != name {
                    return;
                }
                match outcome {
                    Ok(ConfigFileSaveOutcome::Saved(saved)) => {
                        let applied = apply_save(&now.text, &text, saved.hash);
                        let mut next = (*now).clone();
                        next.saved_text = applied.saved_text.clone();
                        next.saved_hash = applied.saved_hash.clone();
                        // The server validated the written text, so it is the saved result.
                        next.saved_check = CheckState::Valid;
                        let next = Rc::new(next);
                        store_draft(&draft_ref, &draft, Some(Rc::clone(&next)));
                        store_conflict(&conflict_ref, &conflict, None);
                        dismissed.set(None);
                        hint.set(false);
                        if applied.edited_since {
                            let seq = raise_seq(&latest_seq);
                            store_check(&check_ref, &check, CheckState::Checking);
                            schedule_check.emit((next, seq));
                        } else {
                            store_check(&check_ref, &check, CheckState::Valid);
                        }
                        services.toastr.success(translate.t(kind.saved_key()));
                    }
                    Ok(ConfigFileSaveOutcome::Invalid(dto)) => {
                        if save_still_current(&now.name, &now.text, &name, &text) {
                            store_check(&check_ref, &check, CheckState::Invalid(dto));
                        }
                    }
                    Ok(ConfigFileSaveOutcome::Conflict(dto)) => {
                        store_conflict(&conflict_ref, &conflict, Some(Rc::new(dto)));
                    }
                    Err(err) => services.toastr.error(err.to_string()),
                }
            });
        })
    };

    let on_error_click = {
        let check_ref = check_ref.clone();
        let draft_ref = draft_ref.clone();
        let cursor = cursor.clone();
        let cursor_seq = cursor_seq.clone();
        Callback::from(move |_: String| {
            let check_now = check_ref.borrow().clone();
            let (CheckState::Invalid(dto), Some(current)) = (&check_now, draft_ref.borrow().clone()) else { return };
            if let Some((line, column)) = focus_position(dto, &current.name) {
                let seq = cursor_seq.borrow().wrapping_add(1);
                *cursor_seq.borrow_mut() = seq;
                cursor.set(Some(CursorTarget { line, column, seq }));
            }
        })
    };

    let invalid_error = match &*check {
        CheckState::Invalid(dto) => Some(dto.clone()),
        _ => None,
    };
    let (marked, can_focus, error_text) = match (&invalid_error, draft.as_ref()) {
        (Some(dto), Some(current)) => {
            let mut parts: Vec<String> = Vec::new();
            if dto.file.as_deref() != Some(current.name.as_str()) {
                if let Some(file) = &dto.file {
                    parts.push(translate.t("MESSAGES.MAPPINGS_ERROR_IN_FILE").replace("{file}", file.as_str()));
                }
            }
            match error_position(dto) {
                Some(ErrorPosition::Script { line, column }) => {
                    parts.push(translate.t("MESSAGES.MAPPINGS_ERROR_IN_SCRIPT"));
                    parts.push(
                        translate
                            .t("MESSAGES.MAPPINGS_ERROR_LINE_COLUMN")
                            .replace("{line}", &line.to_string())
                            .replace("{column}", &column.to_string()),
                    );
                }
                Some(ErrorPosition::File { line, column }) => {
                    parts.push(
                        translate
                            .t("MESSAGES.MAPPINGS_ERROR_LINE_COLUMN")
                            .replace("{line}", &line.to_string())
                            .replace("{column}", &column.to_string()),
                    );
                }
                None => {}
            }
            let text =
                if parts.is_empty() { dto.error.clone() } else { format!("{}\n{}", parts.join(", "), dto.error) };
            (marked_line(dto, &current.name), focus_position(dto, &current.name).is_some(), Some(text))
        }
        _ => (None, false, None),
    };
    let error_box = match &error_text {
        Some(text) => html! {
            <div class="tp__mappings__error" role="alert">
                <span class="tp__mappings__error-text">{ text.clone() }</span>
                if can_focus {
                    <TextButton name={format!("{}_error_goto", kind.file_word())} class="tertiary"
                        title={translate.t("LABEL.MAPPINGS_GO_TO_LINE")} onclick={on_error_click.clone()}/>
                }
            </div>
        },
        None => html! {},
    };

    let conflict_hash = conflict.as_ref().and_then(|dto| dto.hash.clone());
    let conflict_open = conflict.is_some() && *dismissed_conflict != Some(conflict_hash);
    let save_ready = save_enabled(can_write, current_dirty, &check, *saving);
    let selected_name = draft.as_ref().map(|draft| draft.name.clone()).unwrap_or_default();

    let test_mapping_ids: Vec<String> =
        draft.as_ref().map_or_else(Vec::new, |current| mapping_ids_in_text(&current.text));
    let test_effective_mapping = selected_or_first(&test_mapping_ids, &test_mapping_id).map(str::to_string);
    let test_input_names: Vec<String> = services
        .config
        .server_config
        .borrow()
        .as_ref()
        .map_or_else(Vec::new, |config| config.sources.inputs.iter().map(|input| input.name.to_string()).collect());
    let test_effective_input = selected_or_first(&test_input_names, &test_input).map(str::to_string);
    let test_outdated_now = test_result.as_ref().is_some_and(|finished| {
        draft.as_ref().is_some_and(|current| test_result_outdated(&finished.text, &current.text))
    });
    let test_run_disabled = *test_running
        || test_effective_mapping.is_none()
        || test_effective_input.is_none()
        || draft.as_ref().is_some_and(|current| current.unreadable);
    let test_mapping_options: Rc<Vec<DropDownOption>> = Rc::new(
        test_mapping_ids
            .iter()
            .map(|id| {
                DropDownOption::new(
                    id,
                    html! { <span>{ id.clone() }</span> },
                    Some(id) == test_effective_mapping.as_ref(),
                )
            })
            .collect(),
    );
    let test_input_options: Rc<Vec<DropDownOption>> = Rc::new(
        test_input_names
            .iter()
            .map(|name| {
                DropDownOption::new(
                    name,
                    html! { <span>{ name.clone() }</span> },
                    Some(name) == test_effective_input.as_ref(),
                )
            })
            .collect(),
    );
    let test_summary = match test_result.as_ref() {
        Some(finished) => {
            let key = if finished.result.stopped_early {
                "MESSAGES.MAPPINGS_TEST_STOPPED_EARLY"
            } else {
                "MESSAGES.MAPPINGS_TEST_INSPECTED"
            };
            html! { <span class="tp__mappings__status">{ translate.t(key).replace("{count}", &finished.result.inspected.to_string()) }</span> }
        }
        None => html! {},
    };
    let test_result_html = match test_result.as_ref() {
        Some(finished) if finished.result.channels.is_empty() => {
            html! { <NoContent icon="Mapping" text={translate.t("MESSAGES.MAPPINGS_TEST_NO_MATCHES")}/> }
        }
        Some(_) => html! { <Table::<MappingTestChannelDto> definition={(*test_table_definition).clone()}/> },
        None => html! {},
    };
    let test_panel = if kind == ConfigFilesKind::Mapping && can_write && draft.is_some() {
        html! {
            <div class="tp__mappings__test-panel">
                <div class="tp__mappings__test-head">
                    <h3 class="tp__mappings__test-title">{ translate.t("LABEL.MAPPINGS_TEST_RUN") }</h3>
                    { test_summary }
                    if *test_running {
                        <span class="tp__mappings__status">{ translate.t("MESSAGES.MAPPINGS_TEST_RUNNING") }</span>
                    }
                    if test_outdated_now {
                        <span class="tp__mappings__test-outdated">{ translate.t("LABEL.MAPPINGS_TEST_OUTDATED") }</span>
                    }
                </div>
                <div class="tp__mappings__test-controls">
                    { config_field_child!(translate.t("LABEL.MAPPINGS_TEST_MAPPING"), "MAPPING_TEST.MAPPING_ID", "EXPLANATION.MAPPINGS_TEST.MAPPING", {
                        html! { <Select name="mapping_test_mapping" aria_label={Some(translate.t("LABEL.MAPPINGS_TEST_MAPPING"))} options={test_mapping_options.clone()} on_select={on_test_mapping_select.clone()}/> }
                    }) }
                    { config_field_child!(translate.t("LABEL.MAPPINGS_TEST_INPUT"), "MAPPING_TEST.INPUT_NAME", "EXPLANATION.MAPPINGS_TEST.INPUT", {
                        html! { <Select name="mapping_test_input" aria_label={Some(translate.t("LABEL.MAPPINGS_TEST_INPUT"))} options={test_input_options.clone()} on_select={on_test_input_select.clone()}/> }
                    }) }
                    <Input name="mapping_test_search" field_id={Some("MAPPING_TEST.SEARCH".to_string())}
                        label={Some(translate.t("LABEL.MAPPINGS_TEST_SEARCH"))}
                        hint_key={Some("EXPLANATION.MAPPINGS_TEST.SEARCH".to_string())}
                        value={(*test_search).clone()} on_change={Some(on_test_search_change.clone())}/>
                    <Input name="mapping_test_limit" field_id={Some("MAPPING_TEST.LIMIT".to_string())}
                        label={Some(translate.t("LABEL.MAPPINGS_TEST_LIMIT"))}
                        hint_key={Some("EXPLANATION.MAPPINGS_TEST.LIMIT".to_string())}
                        input_type={Some("number".to_string())}
                        value={(*test_limit).clone()} on_change={Some(on_test_limit_change.clone())}/>
                    <TextButton name="mapping_test_run" class="primary"
                        title={translate.t("LABEL.MAPPINGS_TEST_RUN")} disabled={test_run_disabled} onclick={on_run_test.clone()}/>
                </div>
                if let Some(message) = &*test_error {
                    <p class="tp__mappings__banner tp__mappings__banner--error" role="alert">
                        <span class="tp__mappings__error-text">{ message.clone() }</span>
                    </p>
                }
                if *test_running {
                    <LoadingIndicator loading={true}/>
                }
                { test_result_html }
            </div>
        }
    } else {
        html! {}
    };

    let file_actions = match files.as_ref() {
        Some(found) if can_write => html! {
            <FileActions kind={kind} files={Rc::clone(found)} selected={draft.as_ref().map(|draft| draft.name.clone())}
                dirty={current_dirty} on_changed={on_files_changed}/>
        },
        _ => html! {},
    };

    let body = match (files.as_ref(), draft.as_ref()) {
        (Some(found), Some(current)) if !found.is_empty() => {
            let current = (*current).clone();
            let cursor_target = *cursor;
            let file_options = Rc::new(
                found
                    .iter()
                    .map(|file| {
                        let selected = file.name == selected_name;
                        DropDownOption {
                            id: file.name.clone(),
                            label: html! {
                                <span class="tp__mappings__file-head">
                                    <span class="tp__mappings__file-name">{ file.name.clone() }</span>
                                    if selected && current_dirty {
                                        <span class="tp__mappings__dirty-dot" title={translate.t("LABEL.MAPPINGS_UNSAVED")}></span>
                                    }
                                </span>
                            },
                            selected,
                        }
                    })
                    .collect::<Vec<_>>(),
            );
            let on_pick_file = {
                let on_select_file = on_select_file.clone();
                Callback::from(move |(_, selection): (String, DropDownSelection)| {
                    if let Some(name) = selection_first_owned(selection) {
                        on_select_file.emit(name);
                    }
                })
            };
            html! {
                <SplitPane
                    class="tp__mappings__body"
                    initial_size="18rem"
                    min_size="12rem"
                    min_other_size="20rem"
                    storage_key={kind.storage_key()}
                    stack_on_mobile={true}
                    first={html! {
                        <>
                        <Select class="tp__mappings__file-select" name="config-file" aria_label={Some(translate.t("LABEL.FILE"))}
                            options={file_options} on_select={on_pick_file}/>
                        <ul class="tp__mappings__files">
                            { for found.iter().map(|file| {
                                let selected = file.name == selected_name;
                                let name = file.name.clone();
                                let onclick = {
                                    let on_select_file = on_select_file.clone();
                                    Callback::from(move |_: MouseEvent| on_select_file.emit(name.clone()))
                                };
                                let row_class = if selected {
                                    "tp__mappings__file tp__mappings__file--selected"
                                } else {
                                    "tp__mappings__file"
                                };
                                html! {
                                    <li key={file.name.clone()}>
                                        <button type="button" class={row_class} aria-current={selected.then_some("true")} onclick={onclick}>
                                            <span class="tp__mappings__file-head">
                                                <span class="tp__mappings__file-name">{ file.name.clone() }</span>
                                                if selected && current_dirty {
                                                    <span class="tp__mappings__dirty-dot" title={translate.t("LABEL.MAPPINGS_UNSAVED")}></span>
                                                }
                                            </span>
                                            if !file.names.is_empty() {
                                                <span class="tp__mappings__file-ids" title={file.names.join(", ")}>{ file.names.join(", ") }</span>
                                            }
                                        </button>
                                    </li>
                                }
                            }) }
                        </ul>
                        </>
                    }}
                    second={html! {
                        <div class="tp__mappings__editor-pane">
                            <TextEditor value={current.text.clone()} readonly={!can_write || current.unreadable}
                                error_line={marked} cursor_target={cursor_target} on_change={on_text_change.clone()}/>
                        </div>
                    }}
                />
            }
        }
        (Some(found), _) if found.is_empty() => html! {
            <NoContent icon={kind.empty_icon()} text={translate.t(kind.no_files_key())}
                hint={translate.t(kind.no_files_hint_key())}/>
        },
        (_, _) if files.is_none() && load_error.is_some() => html! {
            <div class="tp__mappings__banner tp__mappings__banner--error" role="alert">
                <span class="tp__mappings__error-text">
                    { translate.t(kind.load_failed_key()).replace("{error}", load_error.as_ref().map_or("", String::as_str)) }
                </span>
                <TextButton name={format!("retry_{}_files", kind.file_word())} icon="Refresh" class="primary"
                    title={translate.t("LABEL.RETRY")} onclick={on_retry_load.clone()}/>
            </div>
        },
        _ => html! { <LoadingIndicator loading={true}/> },
    };

    html! {
        <div class="tp__mappings">
            <PageHeader title={translate.t(kind.breadcrumb_key())}
                subtitle={(!selected_name.is_empty()).then(|| selected_name.clone())}>
                if current_dirty {
                    <span class="tp__mappings__status">{ translate.t("LABEL.MAPPINGS_UNSAVED") }</span>
                }
                if matches!(*check, CheckState::Checking) {
                    <span class="tp__mappings__status">{ translate.t("MESSAGES.MAPPINGS_CHECKING") }</span>
                }
                if can_write {
                    <TextButton name={format!("save_{}_file", kind.file_word())} icon="Save" class="primary"
                        title={translate.t("LABEL.SAVE")} disabled={!save_ready} onclick={on_save.clone()}/>
                }
            </PageHeader>
            if !can_write {
                <p class="tp__mappings__hint">{ translate.t(kind.read_only_key()) }</p>
            }
            if draft.as_ref().is_some_and(|draft| draft.unreadable) {
                <p class="tp__mappings__banner tp__mappings__banner--error" role="alert">
                    { translate.t("MESSAGES.MAPPINGS_UNREADABLE") }
                </p>
            }
            if *external_hint && current_dirty {
                <p class="tp__mappings__banner" role="alert">
                    { translate.t(kind.external_change_key()) }
                    <TextButton name={format!("reload_{}_files", kind.file_word())} icon="Refresh" class="tertiary"
                        title={translate.t("LABEL.MAPPINGS_RELOAD_DISCARD")} onclick={reload_files.clone()}/>
                </p>
            }
            if conflict.is_some() && !conflict_open {
                <p class="tp__mappings__banner tp__mappings__banner--error" role="alert">
                    { translate.t("MESSAGES.MAPPINGS_CHANGED_ELSEWHERE_BANNER") }
                    <TextButton name={format!("reload_{}_files", kind.file_word())} icon="Refresh" class="tertiary"
                        title={translate.t("LABEL.MAPPINGS_RELOAD_DISCARD")} onclick={reload_files.clone()}/>
                </p>
            }
            { file_actions }
            { error_box }
            { body }
            { test_panel }
            if (*pending_switch).is_some() {
                { in_body(html! {
                    <ConfirmDialog
                        title={translate.t("MESSAGES.MAPPINGS_CONFIRM_SWITCH").replace("{file}", &selected_name)}
                        ok_caption="LABEL.MAPPINGS_DISCARD" cancel_caption="LABEL.CANCEL"
                        on_confirm={on_switch_confirm.clone()}/>
                }) }
            }
            if conflict_open {
                { in_body(html! {
                    <ConfirmDialog title={translate.t(kind.changed_elsewhere_key())}
                        ok_caption="LABEL.MAPPINGS_RELOAD_DISCARD" cancel_caption="LABEL.MAPPINGS_KEEP_EDITING"
                        close_on_backdrop_click={false} on_confirm={on_conflict_confirm.clone()}/>
                }) }
            }
        </div>
    }
}

#[component]
pub fn MappingsView() -> Html {
    html! { <ConfigFilesView kind={ConfigFilesKind::Mapping}/> }
}

#[component]
pub fn TemplatesView() -> Html {
    html! { <ConfigFilesView kind={ConfigFilesKind::Template}/> }
}
