//! Pure words and rules of the metadata queue view, kept free of Yew so
//! they can be tested: kind labels, age formatting, the row actions a
//! row offers, and the selector a bulk action sends.

use crate::app::components::{Selection, SelectionTarget};
use shared::model::{
    MetadataQueueEntryDto, MetadataQueueFilterDto, MetadataQueueKindDto, MetadataQueueListQueryDto,
    MetadataQueueSelectorDto,
};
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

/// Whether the bulk bar shows: the selection holds a target for the
/// shown filter. The displayed count never gates the bar, because an
/// estimate or a server count of zero still leaves a selection the
/// user must be able to clear.
pub fn bulk_bar_visible(
    selection: &Selection<String, MetadataQueueFilterDto>,
    filter: &MetadataQueueFilterDto,
) -> bool {
    !selection.is_empty_target(filter)
}

/// Whether bulk delete and ignore can act. Explicit ids act whenever
/// any exist. In filter mode a server count of zero is a known zero
/// (sampling rows never count) and disables both; a missing server
/// count is not known zero and leaves them enabled.
pub fn bulk_actions_enabled(
    selection: &Selection<String, MetadataQueueFilterDto>,
    filter: &MetadataQueueFilterDto,
    server_count: Option<u64>,
) -> bool {
    if selection.is_empty_target(filter) {
        return false;
    }
    !selection.is_all_matches() || server_count != Some(0)
}

/// The stored server count when counting starts for the next selector.
/// A count belongs to the selector that produced it: a new selector,
/// or no selector, clears it so the client estimate shows meanwhile
/// and a failed request leaves no stale value behind.
pub fn server_count_at_count_start(
    previous_selector: Option<&MetadataQueueSelectorDto>,
    next_selector: Option<&MetadataQueueSelectorDto>,
    stored_count: Option<u64>,
) -> Option<u64> {
    match (previous_selector, next_selector) {
        (Some(previous), Some(next)) if previous == next => stored_count,
        _ => None,
    }
}

/// The stored server count after a failed count request. A failure
/// for the current generation clears the count, so the client
/// estimate gates the bar again. A stale failure keeps the count a
/// newer request owns. A successful zero stays authoritative.
pub fn server_count_after_failed_count(is_current: bool, stored_count: Option<u64>) -> Option<u64> {
    if is_current {
        None
    } else {
        stored_count
    }
}

/// What a listing request does when the effect re-runs: start a fetch
/// under a new generation, or fold into the in-flight fetch.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ListingStart {
    Start(u64),
    Coalesce,
}

/// Coalesces listing requests by query. A request for the in-flight
/// query marks one pending refresh instead of superseding, so the
/// in-flight answer still applies. A request for another query
/// supersedes under a new generation. Settling the current
/// generation reports the pending refresh once.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct ListingCoalescer {
    in_flight: Option<MetadataQueueListQueryDto>,
    generation: u64,
    pending_refresh: bool,
}

impl ListingCoalescer {
    /// Records a listing request and returns its decision.
    pub fn on_request(&mut self, query: MetadataQueueListQueryDto) -> ListingStart {
        if self.in_flight.as_ref() == Some(&query) {
            self.pending_refresh = true;
            return ListingStart::Coalesce;
        }
        self.generation = self.generation.wrapping_add(1);
        self.in_flight = Some(query);
        self.pending_refresh = false;
        ListingStart::Start(self.generation)
    }

    /// Settles one generation. Returns true once when a refresh pends
    /// for the settled generation. A stale generation changes nothing.
    pub fn on_settled(&mut self, generation: u64) -> bool {
        if generation != self.generation || self.in_flight.is_none() {
            return false;
        }
        self.in_flight = None;
        std::mem::take(&mut self.pending_refresh)
    }

    /// The current generation. Responses from older generations drop.
    pub const fn generation(&self) -> u64 { self.generation }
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
    fn bulk_bar_stays_visible_when_the_estimate_undercounts_to_zero() {
        let filter = MetadataQueueFilterDto::default();
        let mut selection = queue_selection();
        selection.select_all_matches(filter.clone());
        // Two exclusions left the queue on a partial page: the estimate
        // subtracts both and reads zero before the first server answer.
        selection.toggle("a".to_string());
        selection.toggle("b".to_string());
        assert_eq!(displayed_selected_count(&selection, &filter, None, 2), 0);
        assert!(bulk_bar_visible(&selection, &filter), "a non-empty selection keeps the bar and its clear control");
        assert!(bulk_actions_enabled(&selection, &filter, None), "a missing count is not a known zero");

        let empty = queue_selection();
        assert!(!bulk_bar_visible(&empty, &filter));
        assert!(!bulk_actions_enabled(&empty, &filter, None));
    }

    #[test]
    fn bulk_bar_stays_visible_when_the_server_count_is_zero_for_sampling_rows() {
        let filter = MetadataQueueFilterDto::default();
        let mut selection = queue_selection();
        selection.select_all_matches(filter.clone());
        // Sampling rows never count on the server, so the count is zero
        // while every checkbox stays selected.
        assert_eq!(displayed_selected_count(&selection, &filter, Some(0), 26), 0);
        assert!(bulk_bar_visible(&selection, &filter), "clear stays available at a known zero");
        assert!(!bulk_actions_enabled(&selection, &filter, Some(0)), "delete and ignore disable at a known zero");
        assert!(bulk_actions_enabled(&selection, &filter, Some(3)));
        assert!(bulk_actions_enabled(&selection, &filter, None));
    }

    #[test]
    fn bulk_actions_stay_enabled_for_explicit_ids() {
        let filter = MetadataQueueFilterDto::default();
        let mut selection = queue_selection();
        selection.toggle("a".to_string());
        assert!(bulk_bar_visible(&selection, &filter));
        assert!(bulk_actions_enabled(&selection, &filter, Some(0)), "explicit ids count locally, not from the server");
    }

    #[test]
    fn count_start_clears_a_count_from_another_selector() {
        let filter_a =
            MetadataQueueFilterDto { input: Some("input_a".to_string()), ..MetadataQueueFilterDto::default() };
        let filter_b =
            MetadataQueueFilterDto { input: Some("input_b".to_string()), ..MetadataQueueFilterDto::default() };
        let mut selection_a = queue_selection();
        selection_a.select_all_matches(filter_a.clone());
        let selector_a = selector_dto(&selection_a, &filter_a);
        let mut selection_b = queue_selection();
        selection_b.select_all_matches(filter_b.clone());
        let selector_b = selector_dto(&selection_b, &filter_b);

        // Input A counted zero; input B starts counting and shows the
        // client estimate, not the stale zero.
        let stored = server_count_at_count_start(Some(&selector_a), Some(&selector_b), Some(0));
        assert_eq!(stored, None);
        assert_eq!(displayed_selected_count(&selection_b, &filter_b, stored, 7), 7);
        // Re-counting the same selector keeps its last answer.
        assert_eq!(server_count_at_count_start(Some(&selector_a), Some(&selector_a), Some(25)), Some(25));
        assert_eq!(server_count_at_count_start(Some(&selector_a), None, Some(0)), None);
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

    #[test]
    fn failed_count_for_current_selection_clears_the_stored_zero() {
        let filter = MetadataQueueFilterDto { input: Some("input_a".to_string()), ..MetadataQueueFilterDto::default() };
        let mut selection = queue_selection();
        selection.select_all_matches(filter.clone());
        // A successful zero is authoritative and disables the actions.
        assert!(!bulk_actions_enabled(&selection, &filter, Some(0)));
        // The same selector recounts it and fails: the stale zero
        // clears, so the client estimate gates the bar again.
        let after_failure = server_count_after_failed_count(true, Some(0));
        assert_eq!(after_failure, None);
        assert!(bulk_actions_enabled(&selection, &filter, after_failure));
        assert_eq!(displayed_selected_count(&selection, &filter, after_failure, 7), 7);
        // A failure for a stale generation keeps the newer count.
        assert_eq!(server_count_after_failed_count(false, Some(0)), Some(0));
        assert_eq!(server_count_after_failed_count(false, Some(25)), Some(25));
        assert_eq!(server_count_after_failed_count(true, Some(25)), None);
        assert_eq!(server_count_after_failed_count(true, None), None);
    }

    fn listing_query(filter: MetadataQueueFilterDto, page: u32, page_size: u16) -> MetadataQueueListQueryDto {
        MetadataQueueListQueryDto { page, page_size, filter }
    }

    #[test]
    fn metadata_queue_same_query_ticks_coalesce_behind_the_in_flight_listing() {
        let query = listing_query(
            MetadataQueueFilterDto { input: Some("input_a".to_string()), ..MetadataQueueFilterDto::default() },
            1,
            25,
        );
        let mut coalescer = ListingCoalescer::default();
        assert_eq!(coalescer.on_request(query.clone()), ListingStart::Start(1));
        // A steady tick stream folds into one pending refresh and
        // never supersedes: generation 1 still applies when it lands.
        assert_eq!(coalescer.on_request(query.clone()), ListingStart::Coalesce);
        assert_eq!(coalescer.on_request(query.clone()), ListingStart::Coalesce);
        assert_eq!(coalescer.generation(), 1);
        assert!(coalescer.on_settled(1), "the pending refresh runs after the applied answer");
        // The queued refresh starts the next fetch; with no further
        // ticks its settle queues nothing more.
        assert_eq!(coalescer.on_request(query.clone()), ListingStart::Start(2));
        assert!(!coalescer.on_settled(2));
        // A failed settle runs the pending refresh too: the helper
        // sees only the settle, never the outcome.
        assert_eq!(coalescer.on_request(query.clone()), ListingStart::Start(3));
        assert_eq!(coalescer.on_request(query), ListingStart::Coalesce);
        assert!(coalescer.on_settled(3));
        assert!(!coalescer.on_settled(3), "the refresh reports once");
    }

    #[test]
    fn metadata_queue_query_change_supersedes_the_in_flight_listing() {
        let base = listing_query(MetadataQueueFilterDto::default(), 1, 25);
        let mut coalescer = ListingCoalescer::default();
        assert_eq!(coalescer.on_request(base.clone()), ListingStart::Start(1));
        assert_eq!(coalescer.on_request(base.clone()), ListingStart::Coalesce);
        // A filter change supersedes and drops the pending refresh:
        // the new fetch already reads the new query.
        let by_filter = listing_query(
            MetadataQueueFilterDto { input: Some("input_b".to_string()), ..MetadataQueueFilterDto::default() },
            1,
            25,
        );
        assert_eq!(coalescer.on_request(by_filter.clone()), ListingStart::Start(2));
        assert!(!coalescer.on_settled(1), "the superseded answer settles stale");
        assert_eq!(coalescer.on_request(by_filter.clone()), ListingStart::Coalesce, "the new flight survives");
        assert!(coalescer.on_settled(2));
        // Page and page-size changes supersede the same way.
        let by_page = listing_query(MetadataQueueFilterDto::default(), 2, 25);
        assert_eq!(coalescer.on_request(by_page), ListingStart::Start(3));
        let by_size = listing_query(MetadataQueueFilterDto::default(), 2, 50);
        assert_eq!(coalescer.on_request(by_size), ListingStart::Start(4));
        assert!(!coalescer.on_settled(3));
        assert!(!coalescer.on_settled(4));
    }
}
