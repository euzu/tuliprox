//! Pure decisions of the mappings and templates pages: which check answer is current, where an
//! error points, and when saving is allowed. Keeping them here lets the tests pin the behavior
//! without a browser.

use crate::services::{ConfigFileSaveOutcome, ConfigFilesKind};
use shared::model::{ConfigFileDto, ConfigFileErrorDto, ConfigType, MappingTestResultDto};

/// What differs between the pages: the event and the wording.
impl ConfigFilesKind {
    pub const fn config_type(self) -> ConfigType {
        match self {
            Self::Mapping => ConfigType::Mapping,
            Self::Template => ConfigType::Template,
        }
    }

    /// The word in button names, such as `save_mapping_file`.
    pub const fn file_word(self) -> &'static str {
        match self {
            Self::Mapping => "mapping",
            Self::Template => "template",
        }
    }

    pub const fn breadcrumb_key(self) -> &'static str {
        match self {
            Self::Mapping => "LABEL.MAPPINGS",
            Self::Template => "LABEL.TEMPLATES",
        }
    }

    pub const fn saved_key(self) -> &'static str {
        match self {
            Self::Mapping => "MESSAGES.MAPPINGS_SAVED",
            Self::Template => "MESSAGES.TEMPLATES_SAVED",
        }
    }

    pub const fn no_files_key(self) -> &'static str {
        match self {
            Self::Mapping => "MESSAGES.MAPPINGS_NO_FILES",
            Self::Template => "MESSAGES.TEMPLATES_NO_FILES",
        }
    }

    pub const fn no_files_hint_key(self) -> &'static str {
        match self {
            Self::Mapping => "MESSAGES.MAPPINGS_NO_FILES_HINT",
            Self::Template => "MESSAGES.TEMPLATES_NO_FILES_HINT",
        }
    }

    pub const fn changed_elsewhere_key(self) -> &'static str {
        match self {
            Self::Mapping => "MESSAGES.MAPPINGS_CHANGED_ELSEWHERE",
            Self::Template => "MESSAGES.TEMPLATES_CHANGED_ELSEWHERE",
        }
    }

    pub const fn external_change_key(self) -> &'static str {
        match self {
            Self::Mapping => "MESSAGES.MAPPINGS_EXTERNAL_CHANGE",
            Self::Template => "MESSAGES.TEMPLATES_EXTERNAL_CHANGE",
        }
    }

    pub const fn read_only_key(self) -> &'static str {
        match self {
            Self::Mapping => "MESSAGES.MAPPINGS_READ_ONLY",
            Self::Template => "MESSAGES.TEMPLATES_READ_ONLY",
        }
    }

    pub const fn load_failed_key(self) -> &'static str {
        match self {
            Self::Mapping => "MESSAGES.MAPPINGS_LOAD_FAILED",
            Self::Template => "MESSAGES.TEMPLATES_LOAD_FAILED",
        }
    }

    /// The `SplitPane` width slot of this page; the mappings slot keeps its name.
    pub const fn storage_key(self) -> &'static str {
        match self {
            Self::Mapping => "tp-mappings-list-width",
            Self::Template => "tp-templates-list-width",
        }
    }

    pub const fn empty_icon(self) -> &'static str {
        match self {
            Self::Mapping => "Mapping",
            Self::Template => "Text",
        }
    }
}

/// Where the line and column of an error answer point.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ErrorPosition {
    /// Into the text of the named mapping file.
    File { line: usize, column: usize },
    /// Into the text of a mapper script inside the file, not into the file text.
    Script { line: usize, column: usize },
}

/// The position of an error answer, when it carries line and column.
pub fn error_position(error: &ConfigFileErrorDto) -> Option<ErrorPosition> {
    let (line, column) = (error.line?, error.column?);
    if error.in_script {
        Some(ErrorPosition::Script { line, column })
    } else {
        Some(ErrorPosition::File { line, column })
    }
}

/// The file line to mark in the editor: only a file position in the file being edited.
/// Script positions point into a script, so they never mark a file line.
pub fn marked_line(error: &ConfigFileErrorDto, current_file: &str) -> Option<usize> {
    if error.file.as_deref() != Some(current_file) {
        return None;
    }
    match error_position(error) {
        Some(ErrorPosition::File { line, .. }) => Some(line),
        _ => None,
    }
}

/// Whether an error answer can move the editor cursor: only a file position in the edited file.
pub fn focus_position(error: &ConfigFileErrorDto, current_file: &str) -> Option<(usize, usize)> {
    if error.file.as_deref() != Some(current_file) {
        return None;
    }
    match error_position(error) {
        Some(ErrorPosition::File { line, column }) => Some((line, column)),
        _ => None,
    }
}

/// State of the background check of the current text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CheckState {
    /// No check ran for the current text yet.
    Idle,
    /// A check is debounced or in flight.
    Checking,
    /// The current text passed the check.
    Valid,
    /// The current text failed the check.
    Invalid(ConfigFileErrorDto),
    /// The file changed on disk while checking.
    Conflict(ConfigFileErrorDto),
}

impl CheckState {
    /// Whether saving must wait. Only a running check and a failed or conflicting check
    /// block; an unchecked text (Idle) can be saved because the server validates on save.
    pub const fn blocks_save(&self) -> bool {
        matches!(self, CheckState::Checking | CheckState::Invalid(_) | CheckState::Conflict(_))
    }
}

/// The next check sequence number; wraps around like a plain counter.
pub const fn next_seq(seq: u64) -> u64 { seq.wrapping_add(1) }

/// Whether a check answer still belongs to the text on screen. An answer counts only for the
/// newest request, the file and saved hash it was sent for and the exact text it checked;
/// anything later typed makes it stale, as does switching the file or a save that changed
/// the hash.
#[allow(clippy::too_many_arguments)]
pub fn is_current_answer(
    seq: u64,
    latest_seq: u64,
    answer_name: &str,
    current_name: &str,
    answer_text: &str,
    current_text: &str,
    answer_saved_hash: &str,
    current_saved_hash: &str,
) -> bool {
    seq == latest_seq
        && answer_name == current_name
        && answer_text == current_text
        && answer_saved_hash == current_saved_hash
}

/// Whether the draft differs from the text on disk.
pub fn is_dirty(draft_text: &str, saved_text: &str) -> bool { draft_text != saved_text }

/// Whether a reload must keep the draft: while a save is pending the saved
/// text still describes the file before that save, so a draft edited back to
/// it is not clean yet and a reload must not replace it with the saved file.
pub fn draft_survives_load(draft_text: &str, saved_text: &str, saving: bool) -> bool {
    saving || is_dirty(draft_text, saved_text)
}

/// What an edit needs: a text edited back to the saved text restores the check result the
/// saved text itself received, because the file on disk can be broken.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EditAction {
    /// The text matches the saved text again and that text was checked; cancel the pending
    /// check and restore its result.
    RestoreSavedCheck,
    /// The text differs from the saved text, or the saved text was never checked; schedule
    /// a debounced check for it.
    ScheduleCheck,
}

/// Decides the reaction to one edit of the text.
pub fn edit_action(text: &str, saved_text: &str, saved_check: &CheckState) -> EditAction {
    if is_dirty(text, saved_text) {
        EditAction::ScheduleCheck
    } else if matches!(saved_check, CheckState::Valid | CheckState::Invalid(_) | CheckState::Conflict(_)) {
        EditAction::RestoreSavedCheck
    } else {
        // Idle or Checking: the saved text has no result yet, so it needs a check.
        EditAction::ScheduleCheck
    }
}

/// The check result to keep for the saved text after an answer: the answer counts for the
/// saved text only when it checked exactly that text.
pub fn retain_saved_check(
    saved_check: &CheckState,
    checked_text: &str,
    saved_text: &str,
    answer: &CheckState,
) -> CheckState {
    if checked_text == saved_text {
        answer.clone()
    } else {
        saved_check.clone()
    }
}

/// The saved state after a successful save, keeping text typed since the save started.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SaveApply {
    /// The text that was written to disk.
    pub saved_text: String,
    /// The hash of the written text, returned by the server.
    pub saved_hash: String,
    /// Whether the text on screen moved past the written text and needs a new check.
    pub edited_since: bool,
}

/// Decides the draft state after a save: the sent text and the new hash become the saved
/// state, while the text currently on screen stays as the draft text.
pub fn apply_save(current_text: &str, sent_text: &str, new_hash: String) -> SaveApply {
    SaveApply { saved_text: sent_text.to_string(), saved_hash: new_hash, edited_since: current_text != sent_text }
}

/// Whether a save answer still belongs to the text on screen: same file and same text.
pub fn save_still_current(current_name: &str, current_text: &str, name: &str, text: &str) -> bool {
    current_name == name && current_text == text
}

/// Updates the list entry of a saved file with its new text and hash. Returns false when
/// the file is not in the list.
pub fn update_saved_file(files: &mut [ConfigFileDto], name: &str, text: &str, hash: &str) -> bool {
    let Some(file) = files.iter_mut().find(|file| file.name == name) else { return false };
    file.text = text.to_string();
    file.hash = hash.to_string();
    true
}

/// Whether the Save button is offered enabled.
pub fn save_enabled(can_write: bool, dirty: bool, check: &CheckState, saving: bool) -> bool {
    can_write && dirty && !saving && !check.blocks_save()
}

/// Whether the shown text gets one check right away after load or file selection. A file edited by
/// hand can be broken without an edit here; the check needs write permission.
pub fn should_check_on_show(can_write: bool, text: &str, unreadable: bool) -> bool {
    can_write && !text.trim().is_empty() && !unreadable
}

/// The file to show after a (re)load: the current one when it still exists, else the first.
pub fn select_after_load<'a>(names: &[&'a str], current: Option<&'a str>) -> Option<&'a str> {
    current.filter(|name| names.contains(name)).or_else(|| names.first().copied())
}

/// The text as a browser text field holds it, which knows only `\n`.
pub fn text_for_editor(disk_text: &str) -> String { disk_text.replace("\r\n", "\n") }

/// The text as it is written to the file, with the line ends the file had.
pub fn text_for_disk(editor_text: &str, crlf: bool) -> String {
    if crlf {
        editor_text.replace('\n', "\r\n")
    } else {
        editor_text.to_string()
    }
}

/// Whether a reload replaces the shown draft with another file (or none):
/// the test run panel belongs to the file it ran on, so a replacement clears it.
pub fn draft_replaced_on_load(current_name: Option<&str>, next_name: Option<&str>) -> bool { current_name != next_name }

/// Whether the file list refreshes after a settled save. Every outcome counts,
/// the failed request included: a refusal must not leave the pre-save list standing.
pub fn should_refresh_after_save<E>(outcome: &Result<ConfigFileSaveOutcome, E>) -> bool {
    matches!(
        outcome,
        Ok(ConfigFileSaveOutcome::Saved(_) | ConfigFileSaveOutcome::Invalid(_) | ConfigFileSaveOutcome::Conflict(_))
            | Err(_)
    )
}

/// The mapping ids the edited text defines, in text order and without
/// duplicates. The YAML parser reads them, so flow style (`mapping: [{id: x}]`)
/// counts too. Text that does not parse falls back to the line scan, which
/// still finds the plain `id:` lines of a broken edit.
pub fn mapping_ids_in_text(text: &str) -> Vec<String> {
    // Read as text like on the server, so `id: on` or `id: 0x2A` keep their spelling.
    #[derive(serde::Deserialize)]
    struct File {
        mappings: Option<Mappings>,
    }
    #[derive(serde::Deserialize)]
    struct Mappings {
        mapping: Option<Vec<Entry>>,
    }
    #[derive(serde::Deserialize)]
    struct Entry {
        id: Option<String>,
    }
    let Ok(file) = shared::utils::yaml_from_str::<File>(text) else {
        return mapping_ids_by_lines(text);
    };
    let mut ids: Vec<String> = Vec::new();
    for id in file.mappings.and_then(|mappings| mappings.mapping).into_iter().flatten().filter_map(|entry| entry.id) {
        if !id.is_empty() && !ids.contains(&id) {
            ids.push(id);
        }
    }
    ids
}

/// The names of the entries that can move to another file, in text order.
pub fn file_entry_names(kind: ConfigFilesKind, text: &str) -> Vec<String> {
    #[derive(serde::Deserialize)]
    struct File {
        templates: Option<Vec<Entry>>,
    }
    #[derive(serde::Deserialize)]
    struct Entry {
        name: String,
    }
    match kind {
        ConfigFilesKind::Mapping => mapping_ids_in_text(text),
        ConfigFilesKind::Template => shared::utils::yaml_from_str::<File>(text)
            .ok()
            .and_then(|file| file.templates)
            .map(|entries| entries.into_iter().map(|entry| entry.name).collect())
            .unwrap_or_default(),
    }
}

/// The line scan behind [`mapping_ids_in_text`] for text that does not parse:
/// the `id:` key of each list entry; quoted values keep their content without the quotes.
fn mapping_ids_by_lines(text: &str) -> Vec<String> {
    let mut ids: Vec<String> = Vec::new();
    for line in text.lines() {
        let trimmed = line.trim_start();
        let Some(rest) = trimmed.strip_prefix("- id:").or_else(|| trimmed.strip_prefix("id:")) else {
            continue;
        };
        let value = rest.trim();
        let id = if let Some(quoted) = value.strip_prefix('"') {
            quoted.split('"').next().unwrap_or_default()
        } else if let Some(quoted) = value.strip_prefix('\'') {
            quoted.split('\'').next().unwrap_or_default()
        } else {
            value.split_whitespace().next().unwrap_or_default()
        };
        if !id.is_empty() && !ids.iter().any(|known| known == id) {
            ids.push(id.to_string());
        }
    }
    ids
}

/// The selected entry when it is still offered, else the first one.
pub fn selected_or_first<'a>(options: &'a [String], selected: &str) -> Option<&'a str> {
    options.iter().find(|option| option.as_str() == selected).or_else(|| options.first()).map(String::as_str)
}

/// The test run limit of the input text: the server default for text that
/// is no number, clamped to the same bounds the server applies.
pub fn parse_test_limit(text: &str) -> usize {
    match text.trim().parse::<usize>() {
        Ok(limit) => limit.clamp(1, 100),
        Err(_) => 20,
    }
}

/// A finished test run and the editor text and file it ran on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TestRunFinished {
    pub result: MappingTestResultDto,
    pub text: String,
    pub file_name: String,
}

/// Whether a finished test run no longer belongs to the shown text: any
/// edit after the run marks it outdated, while the result itself stays.
pub fn test_result_outdated(run_text: &str, current_text: &str) -> bool { run_text != current_text }

/// Whether a test run answer still belongs to the newest run. An answer
/// that arrives after a newer run started is dropped.
pub const fn is_current_test_run(seq: u64, latest_seq: u64) -> bool { seq == latest_seq }

#[cfg(test)]
mod tests {
    use super::{
        apply_save, draft_survives_load, edit_action, error_position, focus_position, is_current_answer, is_dirty,
        marked_line, next_seq, retain_saved_check, save_enabled, save_still_current, select_after_load,
        should_check_on_show, text_for_disk, text_for_editor, update_saved_file, CheckState, ConfigFileDto,
        ConfigFileErrorDto, EditAction, ErrorPosition, SaveApply,
    };
    fn dto(error: &str, file: Option<&str>, line: Option<usize>, column: Option<usize>) -> ConfigFileErrorDto {
        ConfigFileErrorDto {
            error: error.to_string(),
            file: file.map(str::to_string),
            line,
            column,
            ..ConfigFileErrorDto::default()
        }
    }

    #[test]
    fn yaml_error_position_points_into_the_file() {
        let error = dto("error: line 3 column 5: bad\n --> <input>:3:5\n", Some("a.yml"), Some(3), Some(5));
        assert_eq!(error_position(&error), Some(ErrorPosition::File { line: 3, column: 5 }));
        assert_eq!(marked_line(&error, "a.yml"), Some(3));
        assert_eq!(focus_position(&error, "a.yml"), Some((3, 5)));
    }

    #[test]
    fn script_error_position_points_into_the_script_and_marks_no_file_line() {
        let error = ConfigFileErrorDto {
            in_script: true,
            ..dto(" --> 1:8\n  |\n1 | @Name =\n  |        ^---", Some("a.yml"), Some(1), Some(8))
        };
        assert_eq!(error_position(&error), Some(ErrorPosition::Script { line: 1, column: 8 }));
        assert_eq!(marked_line(&error, "a.yml"), None);
        assert_eq!(focus_position(&error, "a.yml"), None);
    }

    #[test]
    fn error_without_line_or_column_has_no_position() {
        let error = dto("mapping 'x' is used by target(s) tv and was removed", Some("a.yml"), None, None);
        assert_eq!(error_position(&error), None);
        assert_eq!(marked_line(&error, "a.yml"), None);
        let no_column = dto("broken", Some("a.yml"), Some(2), None);
        assert_eq!(error_position(&no_column), None);
    }

    #[test]
    fn error_in_another_file_marks_no_line_in_the_edited_file() {
        let error = dto("bad yaml", Some("b.yml"), Some(4), Some(2));
        assert_eq!(error_position(&error), Some(ErrorPosition::File { line: 4, column: 2 }));
        assert_eq!(marked_line(&error, "a.yml"), None);
        assert_eq!(focus_position(&error, "a.yml"), None);
        assert_eq!(marked_line(&error, "b.yml"), Some(4));
    }

    #[test]
    fn answer_is_current_only_for_the_newest_request_of_the_shown_text() {
        assert!(is_current_answer(7, 7, "a.yml", "a.yml", "text", "text", "h0", "h0"));
        assert!(!is_current_answer(6, 7, "a.yml", "a.yml", "text", "text", "h0", "h0"));
        assert!(!is_current_answer(7, 7, "a.yml", "a.yml", "older", "newer", "h0", "h0"));
        assert!(!is_current_answer(7, 7, "a.yml", "b.yml", "text", "text", "h0", "h0"));
        assert!(!is_current_answer(7, 7, "a.yml", "a.yml", "text", "text ", "h0", "h0"));
        // A save changed the hash while the check ran: its answer (here a 409 conflict
        // against the old hash) must not open a dialog over the successful save.
        assert!(!is_current_answer(7, 7, "a.yml", "a.yml", "text", "text", "h0", "h1"));
    }

    #[test]
    fn only_a_running_failed_or_conflicting_check_blocks_save() {
        let invalid = CheckState::Invalid(dto("bad", None, None, None));
        let conflict = CheckState::Conflict(dto("changed", None, None, None));
        for check in [CheckState::Checking, invalid, conflict] {
            assert!(check.blocks_save());
            assert!(!save_enabled(true, true, &check, false));
        }
        // Idle covers a failed check request; the server validates on save anyway.
        assert!(!CheckState::Idle.blocks_save());
        assert!(!CheckState::Valid.blocks_save());
        assert!(save_enabled(true, true, &CheckState::Valid, false));
        assert!(save_enabled(true, true, &CheckState::Idle, false));
        assert!(!save_enabled(false, true, &CheckState::Valid, false));
        assert!(!save_enabled(true, false, &CheckState::Valid, false));
        assert!(!save_enabled(true, true, &CheckState::Valid, true));
    }

    #[test]
    fn an_edit_back_to_a_checked_saved_text_restores_its_result() {
        assert_eq!(edit_action("same", "same", &CheckState::Valid), EditAction::RestoreSavedCheck);
        assert_eq!(edit_action("", "", &CheckState::Valid), EditAction::RestoreSavedCheck);
        assert_eq!(edit_action("changed", "same", &CheckState::Valid), EditAction::ScheduleCheck);
        assert_eq!(edit_action("same\n", "same", &CheckState::Valid), EditAction::ScheduleCheck);
    }

    #[test]
    fn an_edit_back_to_a_broken_saved_text_restores_the_error_not_valid() {
        let broken = CheckState::Invalid(dto("bad yaml", Some("a.yml"), Some(1), Some(1)));
        assert_eq!(edit_action("mappings: [", "mappings: [", &broken), EditAction::RestoreSavedCheck);
        assert_eq!(
            retain_saved_check(&CheckState::Idle, "mappings: [", "mappings: [", &broken),
            broken,
            "the check of the saved text itself is retained"
        );
        assert_eq!(
            retain_saved_check(&broken, "other text", "mappings: [", &CheckState::Valid),
            broken,
            "an answer for an edited text does not replace the saved text result"
        );
    }

    #[test]
    fn an_edit_back_to_an_unchecked_saved_text_schedules_a_check() {
        assert_eq!(edit_action("same", "same", &CheckState::Idle), EditAction::ScheduleCheck);
        assert_eq!(edit_action("same", "same", &CheckState::Checking), EditAction::ScheduleCheck);
    }

    #[test]
    fn a_save_keeps_text_typed_while_the_request_ran() {
        assert_eq!(
            apply_save("sent", "sent", "h1".to_string()),
            SaveApply { saved_text: "sent".to_string(), saved_hash: "h1".to_string(), edited_since: false }
        );
        assert_eq!(
            apply_save("sent plus more", "sent", "h1".to_string()),
            SaveApply { saved_text: "sent".to_string(), saved_hash: "h1".to_string(), edited_since: true }
        );
    }

    #[test]
    fn a_save_answer_counts_only_for_the_sent_file_and_text() {
        assert!(save_still_current("a.yml", "text", "a.yml", "text"));
        assert!(!save_still_current("a.yml", "newer", "a.yml", "text"));
        assert!(!save_still_current("b.yml", "text", "a.yml", "text"));
    }

    #[test]
    fn saving_updates_only_the_saved_file_in_the_list() {
        let mut files = vec![
            ConfigFileDto {
                name: "a.yml".to_string(),
                text: "old a".to_string(),
                hash: "ha".to_string(),
                ..ConfigFileDto::default()
            },
            ConfigFileDto {
                name: "b.yml".to_string(),
                text: "old b".to_string(),
                hash: "hb".to_string(),
                ..ConfigFileDto::default()
            },
        ];
        assert!(update_saved_file(&mut files, "b.yml", "new b", "hb2"));
        assert_eq!(files[0].text, "old a");
        assert_eq!(files[0].hash, "ha");
        assert_eq!(files[1].text, "new b");
        assert_eq!(files[1].hash, "hb2");
        assert!(!update_saved_file(&mut files, "gone.yml", "x", "hx"));
    }

    #[test]
    fn the_next_sequence_number_wraps_around() {
        assert_eq!(next_seq(41), 42);
        assert_eq!(next_seq(u64::MAX), 0);
    }

    #[test]
    fn a_load_keeps_the_draft_while_a_save_is_pending() {
        // Edited back to the pre-save text while the save runs: the draft is
        // not clean against the coming saved text and must survive the load.
        assert!(draft_survives_load("old", "old", true));
        assert!(!draft_survives_load("old", "old", false));
        assert!(draft_survives_load("new", "old", false));
        assert!(!draft_survives_load("same", "same", false));
    }

    #[test]
    fn dirty_is_exact_text_difference() {
        assert!(!is_dirty("a\nb", "a\nb"));
        assert!(is_dirty("a\nb\n", "a\nb"));
        assert!(is_dirty("", "x"));
        assert!(!is_dirty("", ""));
    }

    #[test]
    fn after_load_the_current_file_wins_when_it_still_exists() {
        let names = ["a.yml", "b.yml"];
        assert_eq!(select_after_load(&names, Some("b.yml")), Some("b.yml"));
        assert_eq!(select_after_load(&names, Some("gone.yml")), Some("a.yml"));
        assert_eq!(select_after_load(&names, None), Some("a.yml"));
        assert_eq!(select_after_load(&[], Some("a.yml")), None);
        assert_eq!(select_after_load(&[], None), None);
    }

    #[test]
    fn a_shown_file_with_text_is_checked_on_open() {
        assert!(should_check_on_show(true, "mappings:", false));
        assert!(!should_check_on_show(false, "mappings:", false), "the check needs write permission");
        assert!(!should_check_on_show(true, "  \n\t", false), "a blank file is not checked");
        assert!(!should_check_on_show(true, "mappings:", true), "an unreadable file is not checked");
    }

    #[test]
    fn line_ends_of_the_file_survive_the_editor() {
        for (disk, crlf) in [("a:\r\n  b\r\n", true), ("a:\n  b\n", false), ("a", false)] {
            let editor = text_for_editor(disk);
            assert!(!editor.contains('\r'));
            assert_eq!(text_for_disk(&editor, crlf), disk);
        }
    }

    #[test]
    fn template_error_in_source_yml_marks_no_line_and_takes_no_focus() {
        let from_source = ConfigFileErrorDto {
            error: "unknown template !FOO!".to_string(),
            file: Some("source.yml".to_string()),
            line: Some(12),
            column: Some(3),
            ..ConfigFileErrorDto::default()
        };
        assert_eq!(marked_line(&from_source, "template.yml"), None);
        assert_eq!(focus_position(&from_source, "template.yml"), None);
        let from_mapping = ConfigFileErrorDto {
            error: "bad script".to_string(),
            file: Some("mappings.yml".to_string()),
            line: Some(2),
            column: Some(1),
            in_script: true,
            ..ConfigFileErrorDto::default()
        };
        assert_eq!(marked_line(&from_mapping, "template.yml"), None);
        assert_eq!(focus_position(&from_mapping, "template.yml"), None);
        let without_file = ConfigFileErrorDto {
            error: "broken".to_string(),
            line: Some(1),
            column: Some(1),
            ..ConfigFileErrorDto::default()
        };
        assert_eq!(marked_line(&without_file, "template.yml"), None);
        assert_eq!(focus_position(&without_file, "template.yml"), None);
    }

    #[test]
    fn template_error_in_the_edited_file_marks_its_line() {
        let error = ConfigFileErrorDto {
            error: "bad yaml".to_string(),
            file: Some("template.yml".to_string()),
            line: Some(4),
            column: Some(2),
            ..ConfigFileErrorDto::default()
        };
        assert_eq!(marked_line(&error, "template.yml"), Some(4));
        assert_eq!(focus_position(&error, "template.yml"), Some((4, 2)));
    }

    #[test]
    fn each_kind_names_its_config_type_keys_and_storage_slot() {
        use super::ConfigFilesKind;
        use shared::model::ConfigType;
        assert_eq!(ConfigFilesKind::Mapping.config_type(), ConfigType::Mapping);
        assert_eq!(ConfigFilesKind::Template.config_type(), ConfigType::Template);
        assert_eq!(ConfigFilesKind::Mapping.breadcrumb_key(), "LABEL.MAPPINGS");
        assert_eq!(ConfigFilesKind::Template.breadcrumb_key(), "LABEL.TEMPLATES");
        assert_eq!(ConfigFilesKind::Mapping.saved_key(), "MESSAGES.MAPPINGS_SAVED");
        assert_eq!(ConfigFilesKind::Template.saved_key(), "MESSAGES.TEMPLATES_SAVED");
        assert_eq!(ConfigFilesKind::Mapping.no_files_hint_key(), "MESSAGES.MAPPINGS_NO_FILES_HINT");
        assert_eq!(ConfigFilesKind::Template.no_files_hint_key(), "MESSAGES.TEMPLATES_NO_FILES_HINT");
        assert_eq!(ConfigFilesKind::Template.read_only_key(), "MESSAGES.TEMPLATES_READ_ONLY");
        assert_eq!(ConfigFilesKind::Mapping.load_failed_key(), "MESSAGES.MAPPINGS_LOAD_FAILED");
        assert_eq!(ConfigFilesKind::Template.load_failed_key(), "MESSAGES.TEMPLATES_LOAD_FAILED");
        assert_eq!(ConfigFilesKind::Mapping.storage_key(), "tp-mappings-list-width");
        assert_eq!(ConfigFilesKind::Template.storage_key(), "tp-templates-list-width");
        assert_ne!(ConfigFilesKind::Mapping.storage_key(), ConfigFilesKind::Template.storage_key());
    }

    #[test]
    fn mapping_ids_come_from_the_edited_text_in_order_without_duplicates() {
        use super::mapping_ids_in_text;
        let text = "mappings:\n  mapping:\n    - id: sports\n      mapper: []\n    - stage: processing\n      id: \"news tonight\"\n    - id: sports\n    - id: 'docs'\n";
        assert_eq!(
            mapping_ids_in_text(text),
            vec!["sports".to_string(), "news tonight".to_string(), "docs".to_string()]
        );
        assert_eq!(mapping_ids_in_text("mappings:\n  mapping: []\n"), Vec::<String>::new());
        assert_eq!(mapping_ids_in_text(""), Vec::<String>::new());
    }

    #[test]
    fn mapping_ids_come_from_flow_style_and_broken_text_still_scans_lines() {
        use super::mapping_ids_in_text;
        assert_eq!(mapping_ids_in_text("mappings:\n  mapping: [{id: sports}]\n"), vec!["sports".to_string()]);
        assert_eq!(
            mapping_ids_in_text("mappings: {mapping: [{id: sports}, {id: news}, {id: sports}]}\n"),
            vec!["sports".to_string(), "news".to_string()]
        );
        assert_eq!(
            mapping_ids_in_text("mappings:\n  mapping:\n    - id: on\n    - id: 0x2A\n    - id: 007\n"),
            vec!["on".to_string(), "0x2A".to_string(), "007".to_string()]
        );
        assert_eq!(
            mapping_ids_in_text("mappings:\n  mapping: [sports\n    - id: broken\n"),
            vec!["broken".to_string()],
            "text that does not parse keeps the line scan result"
        );
    }

    #[test]
    fn every_settled_save_refreshes_the_file_list() {
        use super::should_refresh_after_save;
        use crate::services::ConfigFileSaveOutcome;
        use shared::model::{ConfigFileErrorDto, ConfigFileSavedDto};
        let error = ConfigFileErrorDto {
            error: "broken".to_string(),
            file: Some("a.yml".to_string()),
            line: None,
            column: None,
            in_script: false,
            hash: None,
        };
        assert!(should_refresh_after_save(&Ok::<_, String>(ConfigFileSaveOutcome::Saved(ConfigFileSavedDto {
            name: "a.yml".to_string(),
            hash: "h1".to_string(),
        }))));
        assert!(should_refresh_after_save(&Ok::<_, String>(ConfigFileSaveOutcome::Invalid(error.clone()))));
        assert!(should_refresh_after_save(&Ok::<_, String>(ConfigFileSaveOutcome::Conflict(error))));
        assert!(should_refresh_after_save(&Err::<ConfigFileSaveOutcome, _>("request failed".to_string())));
    }

    #[test]
    fn a_load_replaces_the_draft_only_when_the_file_changes() {
        use super::draft_replaced_on_load;
        assert!(draft_replaced_on_load(Some("a.yml"), Some("b.yml")));
        assert!(draft_replaced_on_load(Some("a.yml"), None));
        assert!(draft_replaced_on_load(None, Some("a.yml")));
        assert!(!draft_replaced_on_load(Some("a.yml"), Some("a.yml")));
        assert!(!draft_replaced_on_load(None, None));
    }

    #[test]
    fn a_test_run_result_is_outdated_after_the_text_changes_and_current_before() {
        use super::{test_result_outdated, TestRunFinished};
        use shared::model::MappingTestResultDto;
        let finished = TestRunFinished {
            result: MappingTestResultDto { inspected: 0, stopped_early: false, channels: vec![] },
            text: "run text".to_string(),
            file_name: "a.yml".to_string(),
        };
        assert!(!test_result_outdated(&finished.text, "run text"));
        assert!(test_result_outdated(&finished.text, "run text plus more"));
        assert!(test_result_outdated(&finished.text, "run tex"));
    }

    #[test]
    fn a_test_run_answer_counts_only_for_the_newest_run() {
        use super::is_current_test_run;
        assert!(is_current_test_run(7, 7));
        assert!(!is_current_test_run(6, 7));
        assert!(!is_current_test_run(8, 7));
    }

    #[test]
    fn the_test_run_limit_defaults_and_clamps_like_the_server() {
        use super::parse_test_limit;
        assert_eq!(parse_test_limit("20"), 20);
        assert_eq!(parse_test_limit(" 5 "), 5);
        assert_eq!(parse_test_limit("0"), 1);
        assert_eq!(parse_test_limit("101"), 100);
        assert_eq!(parse_test_limit(""), 20);
        assert_eq!(parse_test_limit("many"), 20);
    }

    #[test]
    fn the_selected_option_wins_and_a_stale_selection_falls_back_to_the_first() {
        use super::selected_or_first;
        let options = vec!["sports".to_string(), "news".to_string()];
        assert_eq!(selected_or_first(&options, "news"), Some("news"));
        assert_eq!(selected_or_first(&options, "gone"), Some("sports"));
        assert_eq!(selected_or_first(&options, ""), Some("sports"));
        assert_eq!(selected_or_first(&[], "sports"), None);
    }
}
