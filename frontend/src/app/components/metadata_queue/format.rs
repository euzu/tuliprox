//! Pure words and rules of the metadata queue view, kept free of Yew so
//! they can be tested: kind labels, age formatting, the row actions a
//! row offers, and the selector a bulk action sends.

use crate::app::components::{Selection, SelectionTarget};
use shared::model::{MetadataQueueEntryDto, MetadataQueueFilterDto, MetadataQueueKindDto, MetadataQueueSelectorDto};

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
