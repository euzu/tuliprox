//! Pure words and rules of the metadata queue view, kept free of Yew so
//! they can be tested: kind labels, age formatting, the row actions a
//! row offers, and the selector a bulk action sends.

use crate::app::components::{Selection, SelectionTarget};
use shared::model::{MetadataQueueEntryDto, MetadataQueueFilterDto, MetadataQueueKindDto, MetadataQueueSelectorDto};
use std::rc::Rc;

/// The i18n key of a queue kind's name.
pub fn kind_label_key(kind: MetadataQueueKindDto) -> &'static str {
    match kind {
        MetadataQueueKindDto::ResolveVod => "LABEL.METADATA_QUEUE_KIND_RESOLVE_VOD",
        MetadataQueueKindDto::ResolveSeries => "LABEL.METADATA_QUEUE_KIND_RESOLVE_SERIES",
        MetadataQueueKindDto::ProbeLive => "LABEL.METADATA_QUEUE_KIND_PROBE_LIVE",
        MetadataQueueKindDto::ProbeVod => "LABEL.METADATA_QUEUE_KIND_PROBE_VOD",
        MetadataQueueKindDto::ProbeSeries => "LABEL.METADATA_QUEUE_KIND_PROBE_SERIES",
        MetadataQueueKindDto::Sampling => "LABEL.METADATA_QUEUE_KIND_SAMPLING",
    }
}

/// Formats a duration in seconds as `45s`, `3m`, `1h 5m`, or `2d 3h`.
/// Negative values read as `0s`.
pub fn format_age_secs(secs: i64) -> String {
    let secs = secs.max(0);
    if secs < 60 {
        format!("{secs}s")
    } else if secs < 3_600 {
        format!("{}m", secs / 60)
    } else if secs < 86_400 {
        format!("{}h {}m", secs / 3_600, (secs % 3_600) / 60)
    } else {
        format!("{}d {}h", secs / 86_400, (secs % 86_400) / 3_600)
    }
}

/// The age of an entry enqueued at `enqueued_at` (Unix seconds) at `now`.
/// Sampling rows carry no enqueue time and read as `-`.
pub fn format_enqueued_age(enqueued_at: i64, now: i64) -> String {
    if enqueued_at <= 0 {
        "-".to_string()
    } else {
        format_age_secs(now.saturating_sub(enqueued_at))
    }
}

/// Advances a reload counter and returns the new tick. The counter lives
/// in a mutable ref, so every signal increments from the latest value
/// instead of a value captured when the handler was created.
pub fn bump_reload_tick(counter: &mut u32) -> u32 {
    *counter = counter.wrapping_add(1);
    *counter
}

/// The page to show for a list whose page count may have shrunk below the
/// requested page. An empty list stays on page 1.
pub fn clamped_page(page: u32, total_pages: u32) -> u32 {
    if total_pages == 0 {
        1
    } else {
        page.clamp(1, total_pages)
    }
}

/// One action the row menu of an entry offers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RowAction {
    Delete,
    Ignore,
    PauseInput,
    ResumeInput,
}

impl RowAction {
    /// The menu id of this action.
    pub const fn menu_id(self) -> &'static str {
        match self {
            RowAction::Delete => "delete",
            RowAction::Ignore => "ignore",
            RowAction::PauseInput => "pause_input",
            RowAction::ResumeInput => "resume_input",
        }
    }

    /// The menu action behind a menu id.
    pub fn from_menu_id(id: &str) -> Option<Self> {
        Some(match id {
            "delete" => RowAction::Delete,
            "ignore" => RowAction::Ignore,
            "pause_input" => RowAction::PauseInput,
            "resume_input" => RowAction::ResumeInput,
            _ => return None,
        })
    }
}

/// The actions a row offers. Without `PlaylistWrite` a row offers none.
/// A sampling row has no deletable task, so it offers only the pause of
/// its input.
pub fn row_actions(entry_type: MetadataQueueKindDto, can_write: bool, input_paused: bool) -> Vec<RowAction> {
    if !can_write {
        return Vec::new();
    }
    if entry_type == MetadataQueueKindDto::Sampling {
        return vec![if input_paused { RowAction::ResumeInput } else { RowAction::PauseInput }];
    }
    vec![RowAction::Delete, RowAction::Ignore]
}

/// Whether bulk and row actions show at all: only with `PlaylistWrite`.
pub const fn actions_visible(can_write: bool) -> bool { can_write }

/// The selector a bulk action sends for the current selection: explicit
/// ids (sorted for a stable request), or the filter in select-all mode.
/// Stable identity of one queue entry: the entry id without its trailing
/// generation segment. A reason merge bumps the generation, so filter
/// mode matches exclusions by this key; the stored full id still goes
/// to the server, whose exclude match ignores the generation.
pub fn stable_queue_entry_key(id: &str) -> String {
    match id.rsplit_once('.') {
        Some((head, generation)) if !generation.is_empty() && generation.bytes().all(|byte| byte.is_ascii_digit()) => {
            head.to_string()
        }
        _ => id.to_string(),
    }
}

pub fn selector_dto(
    selection: &Selection<String, MetadataQueueFilterDto>,
    filter: &MetadataQueueFilterDto,
) -> MetadataQueueSelectorDto {
    match selection.target(filter) {
        SelectionTarget::Ids(mut ids) => {
            ids.sort();
            MetadataQueueSelectorDto::Ids { ids }
        }
        SelectionTarget::Filter(filter, mut exclude) => {
            exclude.sort();
            MetadataQueueSelectorDto::Filter { filter, exclude }
        }
    }
}

/// The shown entries behind an explicit selection, or none when a
/// selected id is not shown. An unseen selected row can carry any type
/// or input, so a selection that reaches off the page proves nothing.
fn uniform_selected_entries<'a>(
    selection: &Selection<String, MetadataQueueFilterDto>,
    entries: &'a [Rc<MetadataQueueEntryDto>],
) -> Option<Vec<&'a MetadataQueueEntryDto>> {
    if selection.is_all_matches() {
        return None;
    }
    let ids = selection.selected_ids();
    if ids.is_empty() {
        return None;
    }
    let mut selected = Vec::with_capacity(ids.len());
    for id in &ids {
        selected.push(entries.iter().find(|entry| &entry.id == id)?.as_ref());
    }
    Some(selected)
}

/// The type a per-type pause acts on: the filter type, else the one
/// type every selected row shares. A mixed selection yields none, so
/// the pause item stays disabled instead of pausing a random type.
pub fn pause_type_target(
    filter_type: Option<MetadataQueueKindDto>,
    selection: &Selection<String, MetadataQueueFilterDto>,
    entries: &[Rc<MetadataQueueEntryDto>],
) -> Option<MetadataQueueKindDto> {
    if let Some(kind) = filter_type {
        return Some(kind);
    }
    let selected = uniform_selected_entries(selection, entries)?;
    let first = selected.first()?;
    selected.iter().all(|entry| entry.entry_type == first.entry_type).then_some(first.entry_type)
}

/// The input a per-input pause acts on: the filter input, else the one
/// input every selected row shares. A mixed selection yields none.
pub fn pause_input_target(
    filter_input: Option<&str>,
    selection: &Selection<String, MetadataQueueFilterDto>,
    entries: &[Rc<MetadataQueueEntryDto>],
) -> Option<String> {
    if let Some(input) = filter_input.filter(|input| !input.is_empty()) {
        return Some(input.to_string());
    }
    let selected = uniform_selected_entries(selection, entries)?;
    let first = selected.first()?;
    selected.iter().all(|entry| entry.input == first.input).then_some(first.input.clone())
}

/// The selected count the bar shows. Explicit ids count locally. In
/// filter mode the server count covers the whole query, so an off-page
/// exclusion leaves the count on every page; until the first answer
/// lands, the total minus the exclusions is the last known estimate.
pub fn displayed_selected_count(
    selection: &Selection<String, MetadataQueueFilterDto>,
    filter: &MetadataQueueFilterDto,
    server_count: Option<u64>,
    total_matches: u64,
) -> u64 {
    match selection.target(filter) {
        SelectionTarget::Ids(ids) => ids.len() as u64,
        SelectionTarget::Filter(_, exclude) => {
            server_count.unwrap_or_else(|| total_matches.saturating_sub(exclude.len() as u64))
        }
    }
}

/// Whether an entry's input is paused under the given pause state.
pub fn input_is_paused(entry: &MetadataQueueEntryDto, paused_inputs: &[String]) -> bool {
    paused_inputs.iter().any(|input| input == &entry.input)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn format_age_secs_exact_boundaries() {
        assert_eq!(format_age_secs(-5), "0s");
        assert_eq!(format_age_secs(0), "0s");
        assert_eq!(format_age_secs(45), "45s");
        assert_eq!(format_age_secs(59), "59s");
        assert_eq!(format_age_secs(60), "1m");
        assert_eq!(format_age_secs(180), "3m");
        assert_eq!(format_age_secs(3_599), "59m");
        assert_eq!(format_age_secs(3_600), "1h 0m");
        assert_eq!(format_age_secs(3_900), "1h 5m");
        assert_eq!(format_age_secs(86_399), "23h 59m");
        assert_eq!(format_age_secs(86_400), "1d 0h");
        assert_eq!(format_age_secs(183_600), "2d 3h");
        assert_eq!(format_enqueued_age(1_700_000_100, 1_700_000_000), "0s");
        assert_eq!(format_enqueued_age(1_700_000_000, 1_700_000_180), "3m");
        assert_eq!(format_enqueued_age(0, 1_700_000_000), "-");
        assert_eq!(format_enqueued_age(-5, 1_700_000_000), "-");
    }

    #[test]
    fn reload_tick_increments_on_every_signal() {
        let mut counter = 0u32;
        assert_eq!(bump_reload_tick(&mut counter), 1);
        assert_eq!(bump_reload_tick(&mut counter), 2);
        assert_eq!(bump_reload_tick(&mut counter), 3);
    }

    #[test]
    fn page_clamps_to_the_last_available_page() {
        assert_eq!(clamped_page(9, 3), 3);
        assert_eq!(clamped_page(2, 3), 2);
        assert_eq!(clamped_page(1, 0), 1);
        assert_eq!(clamped_page(5, 0), 1);
    }

    #[test]
    fn row_actions_follow_permission_and_sampling() {
        assert_eq!(row_actions(MetadataQueueKindDto::ResolveVod, false, false), Vec::<RowAction>::new());
        assert_eq!(
            row_actions(MetadataQueueKindDto::ResolveVod, true, false),
            vec![RowAction::Delete, RowAction::Ignore]
        );
        assert_eq!(row_actions(MetadataQueueKindDto::Sampling, true, false), vec![RowAction::PauseInput]);
        assert_eq!(row_actions(MetadataQueueKindDto::Sampling, true, true), vec![RowAction::ResumeInput]);
        assert_eq!(row_actions(MetadataQueueKindDto::Sampling, false, true), Vec::<RowAction>::new());
    }

    #[test]
    fn metadata_queue_actions_visible_only_with_playlist_write() {
        assert!(actions_visible(true));
        assert!(!actions_visible(false));
    }

    #[test]
    fn stable_queue_entry_key_drops_only_the_generation() {
        assert_eq!(stable_queue_entry_key("mq1.input%20a.vod.42.7"), "mq1.input%20a.vod.42");
        assert_eq!(stable_queue_entry_key("mq1.in.sampling.3"), "mq1.in.sampling");
        assert_eq!(stable_queue_entry_key("mq1.in.vod.x"), "mq1.in.vod.x");
        assert_eq!(stable_queue_entry_key("plain"), "plain");
    }

    fn queue_entry(id: &str, input: &str, entry_type: MetadataQueueKindDto) -> Rc<MetadataQueueEntryDto> {
        Rc::new(MetadataQueueEntryDto {
            id: id.to_string(),
            input: input.to_string(),
            entry_type,
            tmdb: false,
            title: None,
            group: None,
            enqueued_at: 0,
        })
    }

    fn queue_selection() -> Selection<String, MetadataQueueFilterDto> {
        Selection::with_stable_key(|id: &String| id.clone())
    }

    #[test]
    fn pause_targets_follow_a_uniform_explicit_selection() {
        let entries = vec![
            queue_entry("a", "input_a", MetadataQueueKindDto::ResolveVod),
            queue_entry("b", "input_a", MetadataQueueKindDto::ResolveVod),
            queue_entry("c", "input_b", MetadataQueueKindDto::ProbeLive),
        ];
        let mut selection = queue_selection();
        selection.toggle("a".to_string());
        selection.toggle("b".to_string());
        assert_eq!(pause_type_target(None, &selection, &entries), Some(MetadataQueueKindDto::ResolveVod));
        assert_eq!(pause_input_target(None, &selection, &entries), Some("input_a".to_string()));
    }

    #[test]
    fn pause_targets_reject_a_mixed_explicit_selection() {
        let entries = vec![
            queue_entry("a", "input_a", MetadataQueueKindDto::ResolveVod),
            queue_entry("b", "input_b", MetadataQueueKindDto::ProbeLive),
        ];
        let mut selection = queue_selection();
        selection.toggle("a".to_string());
        selection.toggle("b".to_string());
        assert_eq!(pause_type_target(None, &selection, &entries), None, "mixed types offer no type pause");
        assert_eq!(pause_input_target(None, &selection, &entries), None, "mixed inputs offer no input pause");
    }

    #[test]
    fn pause_targets_stay_dimension_local_when_one_dimension_is_mixed() {
        let entries = vec![
            queue_entry("a", "input_a", MetadataQueueKindDto::ResolveVod),
            queue_entry("b", "input_b", MetadataQueueKindDto::ResolveVod),
        ];
        let mut selection = queue_selection();
        selection.toggle("a".to_string());
        selection.toggle("b".to_string());
        assert_eq!(pause_type_target(None, &selection, &entries), Some(MetadataQueueKindDto::ResolveVod));
        assert_eq!(pause_input_target(None, &selection, &entries), None);
    }

    #[test]
    fn pause_targets_reject_selected_rows_off_the_page() {
        let entries = vec![queue_entry("a", "input_a", MetadataQueueKindDto::ResolveVod)];
        let mut selection = queue_selection();
        selection.toggle("a".to_string());
        selection.toggle("elsewhere".to_string());
        assert_eq!(pause_type_target(None, &selection, &entries), None, "an unseen row proves no uniform type");
        assert_eq!(pause_input_target(None, &selection, &entries), None, "an unseen row proves no uniform input");
    }

    #[test]
    fn pause_targets_take_the_filter_over_a_mixed_selection() {
        let entries = vec![
            queue_entry("a", "input_a", MetadataQueueKindDto::ResolveVod),
            queue_entry("b", "input_b", MetadataQueueKindDto::ProbeLive),
        ];
        let mut selection = queue_selection();
        selection.toggle("a".to_string());
        selection.toggle("b".to_string());
        assert_eq!(
            pause_type_target(Some(MetadataQueueKindDto::Sampling), &selection, &entries),
            Some(MetadataQueueKindDto::Sampling)
        );
        assert_eq!(pause_input_target(Some("input_b"), &selection, &entries), Some("input_b".to_string()));
    }

    #[test]
    fn pause_targets_need_a_filter_in_all_matches_mode() {
        let entries = vec![queue_entry("a", "input_a", MetadataQueueKindDto::ResolveVod)];
        let mut selection = queue_selection();
        selection.select_all_matches(MetadataQueueFilterDto::default());
        assert_eq!(pause_type_target(None, &selection, &entries), None);
        assert_eq!(pause_input_target(None, &selection, &entries), None);
        assert_eq!(
            pause_type_target(Some(MetadataQueueKindDto::ProbeVod), &selection, &entries),
            Some(MetadataQueueKindDto::ProbeVod)
        );
        assert_eq!(pause_input_target(Some("input_a"), &selection, &entries), Some("input_a".to_string()));
    }

    #[test]
    fn displayed_count_counts_explicit_ids_locally() {
        let filter = MetadataQueueFilterDto::default();
        let mut selection = queue_selection();
        selection.toggle("a".to_string());
        selection.toggle("b".to_string());
        assert_eq!(displayed_selected_count(&selection, &filter, Some(99), 42), 2);
        assert_eq!(displayed_selected_count(&selection, &filter, None, 42), 2);
    }

    #[test]
    fn displayed_count_takes_the_server_number_in_filter_mode() {
        let filter = MetadataQueueFilterDto { input: Some("input_a".to_string()), ..MetadataQueueFilterDto::default() };
        let mut selection = queue_selection();
        selection.select_all_matches(filter.clone());
        selection.toggle("mq1.in.vod.2.5".to_string());
        // 26 matches, one exclusion still in the queue: 25 on every page.
        assert_eq!(displayed_selected_count(&selection, &filter, Some(25), 26), 25);
        // A departed exclusion no longer subtracts on the server.
        assert_eq!(displayed_selected_count(&selection, &filter, Some(26), 26), 26);
    }

    #[test]
    fn displayed_count_estimates_until_the_first_server_answer() {
        let filter = MetadataQueueFilterDto::default();
        let mut selection = queue_selection();
        selection.select_all_matches(filter.clone());
        selection.toggle("a".to_string());
        selection.toggle("b".to_string());
        assert_eq!(displayed_selected_count(&selection, &filter, None, 26), 24);
        // A stale filter snapshot shows no selection.
        let other = MetadataQueueFilterDto { input: Some("input_b".to_string()), ..MetadataQueueFilterDto::default() };
        assert_eq!(displayed_selected_count(&selection, &other, Some(24), 26), 0);
    }

    #[test]
    fn selector_dto_yields_sorted_ids_or_the_filter() {
        let filter = MetadataQueueFilterDto { input: Some("input_a".to_string()), ..MetadataQueueFilterDto::default() };
        let mut selection = Selection::with_stable_key(|id: &String| id.clone());
        selection.toggle("b".to_string());
        selection.toggle("a".to_string());
        assert_eq!(
            selector_dto(&selection, &filter),
            MetadataQueueSelectorDto::Ids { ids: vec!["a".to_string(), "b".to_string()] }
        );
        selection.select_all_matches(filter.clone());
        assert_eq!(
            selector_dto(&selection, &filter),
            MetadataQueueSelectorDto::Filter { filter: filter.clone(), exclude: Vec::new() }
        );
        selection.toggle("b".to_string());
        selection.toggle("a".to_string());
        assert_eq!(
            selector_dto(&selection, &filter),
            MetadataQueueSelectorDto::Filter { filter, exclude: vec!["a".to_string(), "b".to_string()] }
        );
    }
}
