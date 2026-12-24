//! Row selection over a paged list, in two modes: explicit ids, or every
//! entry matching a filter. The filter mode carries the filter itself, so
//! a caller sends the filter to the server instead of ids it never saw.

use std::collections::HashSet;

/// What a bulk action acts on: the selected ids, or every filter match
/// except the excluded ids the user unchecked.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SelectionTarget<I, F> {
    Ids(Vec<I>),
    Filter(F, Vec<I>),
}

#[derive(Debug, Clone)]
enum SelectionMode<I, F> {
    Ids(HashSet<I>),
    AllMatches { filter: F, excluded: HashSet<I> },
}

/// Selection state of one paged list. Ids stay selected across pages in
/// `Ids` mode; rows toggled off in filter mode land in `excluded`.
#[derive(Debug, Clone)]
pub struct Selection<I, F> {
    mode: SelectionMode<I, F>,
    stable_key: Option<fn(&I) -> I>,
    revision: u64,
}

impl<I, F> Selection<I, F>
where
    I: Clone + Eq + std::hash::Hash,
    F: Clone + PartialEq,
{
    /// An empty selection whose filter mode matches exclusions by the
    /// stable key of an id: a refreshed row with a new generation still
    /// counts as the excluded row, while the stored id stays the full
    /// one the server resolves.
    pub fn with_stable_key(stable_key: fn(&I) -> I) -> Self {
        Self { mode: SelectionMode::Ids(HashSet::new()), stable_key: Some(stable_key), revision: 0 }
    }

    fn stable_matches(stable_key: Option<fn(&I) -> I>, left: &I, right: &I) -> bool {
        match stable_key {
            Some(key) => key(left) == key(right),
            None => left == right,
        }
    }

    fn excluded_contains(stable_key: Option<fn(&I) -> I>, excluded: &HashSet<I>, id: &I) -> bool {
        excluded.iter().any(|candidate| Self::stable_matches(stable_key, candidate, id))
    }

    fn excluded_remove(stable_key: Option<fn(&I) -> I>, excluded: &mut HashSet<I>, id: &I) -> bool {
        let before = excluded.len();
        excluded.retain(|candidate| !Self::stable_matches(stable_key, candidate, id));
        excluded.len() != before
    }

    /// Whether the mode selects every filter match.
    pub fn is_all_matches(&self) -> bool { matches!(self.mode, SelectionMode::AllMatches { .. }) }

    /// Whether `id` is selected. In filter mode every row counts as
    /// selected except the excluded ones.
    pub fn is_selected(&self, id: &I) -> bool {
        match &self.mode {
            SelectionMode::Ids(ids) => ids.contains(id),
            SelectionMode::AllMatches { excluded, .. } => !Self::excluded_contains(self.stable_key, excluded, id),
        }
    }

    /// Toggles one row.
    pub fn toggle(&mut self, id: I) {
        self.revision += 1;
        let stable_key = self.stable_key;
        match &mut self.mode {
            SelectionMode::Ids(ids) => {
                if !ids.insert(id.clone()) {
                    ids.remove(&id);
                }
            }
            SelectionMode::AllMatches { excluded, .. } => {
                if !Self::excluded_remove(stable_key, excluded, &id) {
                    excluded.insert(id);
                }
            }
        }
    }

    /// Whether every id of a page is selected.
    pub fn page_all_selected(&self, page_ids: &[I]) -> bool {
        !page_ids.is_empty() && page_ids.iter().all(|id| self.is_selected(id))
    }

    /// Selects a whole page, or deselects it when every row already is
    /// selected.
    pub fn toggle_page(&mut self, page_ids: &[I]) {
        self.revision += 1;
        let stable_key = self.stable_key;
        let deselect = self.page_all_selected(page_ids);
        for id in page_ids {
            match &mut self.mode {
                SelectionMode::Ids(ids) => {
                    if deselect {
                        ids.remove(id);
                    } else {
                        ids.insert(id.clone());
                    }
                }
                SelectionMode::AllMatches { excluded, .. } => {
                    if deselect {
                        if !Self::excluded_contains(stable_key, excluded, id) {
                            excluded.insert(id.clone());
                        }
                    } else {
                        Self::excluded_remove(stable_key, excluded, id);
                    }
                }
            }
        }
    }

    /// Switches to filter mode: every entry matching `filter` counts as
    /// selected.
    pub fn select_all_matches(&mut self, filter: F) {
        self.revision += 1;
        self.mode = SelectionMode::AllMatches { filter, excluded: HashSet::new() };
    }

    /// Drops every selection. Callers invoke this when the filter changes,
    /// so a stale filter snapshot can never drive an action.
    pub fn clear(&mut self) {
        self.revision += 1;
        self.mode = SelectionMode::Ids(HashSet::new());
    }

    /// Monotonic counter of selection changes. An action captures it at
    /// submit and clears only when it still matches, so a selection made
    /// while the request ran survives the completion.
    pub fn revision(&self) -> u64 { self.revision }

    /// Clears the selection only when no change landed after `revision`.
    /// Returns whether it cleared.
    pub fn clear_if_revision(&mut self, revision: u64) -> bool {
        if self.revision != revision {
            return false;
        }
        self.revision += 1;
        self.mode = SelectionMode::Ids(HashSet::new());
        true
    }

    /// Keeps only ids still present in `still_present`. Ids mode only;
    /// filter mode keeps its exclusions until `retain_exclusions` prunes
    /// them. Pruning is maintenance and leaves the revision untouched, so
    /// a completed action can still clear the selection.
    pub fn retain_ids(&mut self, still_present: &[I]) -> bool {
        let SelectionMode::Ids(ids) = &mut self.mode else { return false };
        let before = ids.len();
        ids.retain(|id| still_present.contains(id));
        ids.len() != before
    }

    /// Keeps only exclusions still present in `still_present`, matched
    /// by stable key. Callers pass the full match set when one page
    /// holds every match, so rows that left the queue stop counting.
    /// Pruning is maintenance and leaves the revision untouched, so a
    /// completed action can still clear the selection.
    pub fn retain_exclusions(&mut self, still_present: &[I]) -> bool {
        let stable_key = self.stable_key;
        let SelectionMode::AllMatches { excluded, .. } = &mut self.mode else { return false };
        let before = excluded.len();
        excluded.retain(|candidate| {
            still_present.iter().any(|present| Self::stable_matches(stable_key, candidate, present))
        });
        excluded.len() != before
    }

    /// The action target for the filter the list currently shows. A stale
    /// filter snapshot yields no ids instead of acting on the old filter.
    pub fn target(&self, current_filter: &F) -> SelectionTarget<I, F> {
        match &self.mode {
            SelectionMode::Ids(ids) => SelectionTarget::Ids(ids.iter().cloned().collect()),
            SelectionMode::AllMatches { filter, excluded } if filter == current_filter => {
                SelectionTarget::Filter(filter.clone(), excluded.iter().cloned().collect())
            }
            SelectionMode::AllMatches { .. } => SelectionTarget::Ids(Vec::new()),
        }
    }

    /// Whether the action target for the shown filter holds nothing:
    /// no explicit ids, or a stale filter snapshot. A filter-mode
    /// target with a matching filter is never empty here, because the
    /// match set size lives outside the selection.
    pub fn is_empty_target(&self, current_filter: &F) -> bool {
        match &self.mode {
            SelectionMode::Ids(ids) => ids.is_empty(),
            SelectionMode::AllMatches { filter, .. } => filter != current_filter,
        }
    }

    /// The selected ids in `Ids` mode; empty in filter mode.
    pub fn selected_ids(&self) -> Vec<I> {
        match &self.mode {
            SelectionMode::Ids(ids) => ids.iter().cloned().collect(),
            SelectionMode::AllMatches { .. } => Vec::new(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text_selection() -> Selection<String, String> { Selection::with_stable_key(|id: &String| id.clone()) }

    #[test]
    fn selection_toggle_adds_and_removes_ids() {
        let mut selection = text_selection();
        assert!(!selection.is_selected(&"a".to_string()));
        selection.toggle("a".to_string());
        assert!(selection.is_selected(&"a".to_string()));
        assert_eq!(selection.selected_ids().len(), 1);
        selection.toggle("a".to_string());
        assert!(!selection.is_selected(&"a".to_string()));
        assert_eq!(selection.selected_ids().len(), 0);
    }

    #[test]
    fn selection_page_selects_and_deselects_the_whole_page() {
        let mut selection = text_selection();
        let page = vec!["a".to_string(), "b".to_string(), "c".to_string()];
        assert!(!selection.page_all_selected(&page));
        selection.toggle_page(&page);
        assert!(selection.page_all_selected(&page));
        assert_eq!(selection.selected_ids().len(), 3);
        selection.toggle("d".to_string());
        assert_eq!(selection.selected_ids().len(), 4);
        selection.toggle_page(&page);
        assert!(!selection.page_all_selected(&page));
        assert_eq!(selection.selected_ids(), vec!["d".to_string()]);
    }

    #[test]
    fn selection_empty_target_depends_on_mode_and_shown_filter() {
        let mut selection = text_selection();
        assert!(selection.is_empty_target(&"input:input_a".to_string()));
        selection.toggle("a".to_string());
        assert!(!selection.is_empty_target(&"input:input_a".to_string()));

        selection.select_all_matches("input:input_a".to_string());
        selection.toggle("b".to_string());
        assert!(
            !selection.is_empty_target(&"input:input_a".to_string()),
            "filter mode with an exclusion stays a target"
        );
        assert!(selection.is_empty_target(&"input:input_b".to_string()), "a stale filter snapshot is an empty target");

        selection.clear();
        assert!(selection.is_empty_target(&"input:input_a".to_string()));
    }

    #[test]
    fn selection_all_matches_yields_the_filter_not_ids() {
        let mut selection = text_selection();
        selection.toggle("a".to_string());
        selection.select_all_matches("input:input_a".to_string());
        assert!(selection.is_all_matches());
        assert_eq!(
            selection.target(&"input:input_a".to_string()),
            SelectionTarget::Filter("input:input_a".to_string(), Vec::new())
        );
        assert_eq!(selection.selected_ids(), Vec::<String>::new());
    }

    #[test]
    fn selection_excluded_rows_stay_unselected_in_all_matches_mode() {
        let mut selection = text_selection();
        selection.select_all_matches("input:input_a".to_string());
        selection.toggle("b".to_string());
        assert!(selection.is_selected(&"a".to_string()));
        assert!(!selection.is_selected(&"b".to_string()));
        selection.toggle("b".to_string());
        assert!(selection.is_selected(&"b".to_string()));
    }

    #[test]
    fn selection_all_matches_target_carries_excluded_ids() {
        let mut selection = text_selection();
        selection.select_all_matches("input:input_a".to_string());
        selection.toggle("b".to_string());
        selection.toggle("c".to_string());
        let mut excluded = match selection.target(&"input:input_a".to_string()) {
            SelectionTarget::Filter(_, excluded) => excluded,
            SelectionTarget::Ids(_) => panic!("filter mode yields a filter target"),
        };
        excluded.sort();
        assert_eq!(excluded, vec!["b".to_string(), "c".to_string()]);
    }

    fn strip_generation(id: &str) -> String {
        id.rsplit_once('.').map_or_else(|| id.to_string(), |(head, _)| head.to_string())
    }

    fn queue_selection() -> Selection<String, String> { Selection::with_stable_key(|id: &String| strip_generation(id)) }

    #[test]
    fn selection_exclusion_follows_a_row_across_generations() {
        let mut selection = queue_selection();
        selection.select_all_matches("input:input_a".to_string());
        selection.toggle("mq1.in.vod.2.5".to_string());
        assert!(!selection.is_selected(&"mq1.in.vod.2.9".to_string()), "generation bump keeps the exclusion");
        selection.toggle("mq1.in.vod.2.9".to_string());
        assert!(selection.is_selected(&"mq1.in.vod.2.9".to_string()), "recheck removes the older exclusion");
    }

    #[test]
    fn selection_page_toggle_matches_rows_across_generations() {
        let mut selection = queue_selection();
        selection.select_all_matches("input:input_a".to_string());
        selection.toggle("mq1.in.vod.2.5".to_string());
        let page = vec!["mq1.in.vod.2.9".to_string(), "mq1.in.vod.3.1".to_string()];
        assert!(!selection.page_all_selected(&page));
        selection.toggle_page(&page);
        assert!(selection.page_all_selected(&page));
    }

    #[test]
    fn selection_target_keeps_the_stored_excluded_id() {
        let mut selection = queue_selection();
        selection.select_all_matches("input:input_a".to_string());
        selection.toggle("mq1.in.vod.2.5".to_string());
        assert_eq!(
            selection.target(&"input:input_a".to_string()),
            SelectionTarget::Filter("input:input_a".to_string(), vec!["mq1.in.vod.2.5".to_string()])
        );
    }

    #[test]
    fn selection_pruned_exclusion_no_longer_excludes() {
        let mut selection = text_selection();
        selection.select_all_matches("input:input_a".to_string());
        selection.toggle("b".to_string());
        selection.retain_exclusions(&["a".to_string()]);
        assert!(selection.is_selected(&"b".to_string()), "the departed row is no longer excluded");
    }

    #[test]
    fn selection_pruning_departed_exclusions_keeps_the_revision() {
        let mut selection = text_selection();
        selection.select_all_matches("input:input_a".to_string());
        selection.toggle("b".to_string());
        let submitted = selection.revision();
        assert!(selection.retain_exclusions(&["a".to_string()]), "the departed exclusion leaves");
        assert_eq!(selection.revision(), submitted, "pruning is maintenance, not a user edit");
        assert!(selection.clear_if_revision(submitted), "the completed action still clears");
        assert!(!selection.is_all_matches());
    }

    #[test]
    fn selection_exclusions_stay_identified_until_pruned() {
        let mut selection = queue_selection();
        selection.select_all_matches("input:input_a".to_string());
        selection.toggle("mq1.in.vod.2.5".to_string());
        selection.toggle("mq1.in.vod.3.5".to_string());
        selection.toggle("mq1.in.vod.4.5".to_string());
        // The target still carries every exclusion, on or off the page.
        // Whether one still counts is the server count question; the
        // identities stay until whole-query evidence prunes them.
        let SelectionTarget::Filter(_, excluded) = selection.target(&"input:input_a".to_string()) else {
            panic!("filter mode yields a filter target");
        };
        assert_eq!(excluded.len(), 3);
        assert!(!selection.is_selected(&"mq1.in.vod.4.9".to_string()));
    }

    #[test]
    fn selection_clear_if_revision_keeps_newer_changes() {
        let mut selection = text_selection();
        selection.toggle("a".to_string());
        let submitted = selection.revision();
        selection.toggle("b".to_string());
        assert!(!selection.clear_if_revision(submitted), "a change after submit stays");
        assert!(selection.is_selected(&"b".to_string()));
        assert!(selection.clear_if_revision(selection.revision()));
        assert_eq!(selection.selected_ids().len(), 0);
    }

    #[test]
    fn selection_retain_ids_drops_only_departed_ids() {
        let mut selection = text_selection();
        selection.toggle("a".to_string());
        selection.toggle("b".to_string());
        selection.toggle("c".to_string());
        let submitted = selection.revision();
        assert!(selection.retain_ids(&["b".to_string(), "c".to_string()]));
        let mut kept = selection.selected_ids();
        kept.sort();
        assert_eq!(kept, vec!["b".to_string(), "c".to_string()]);
        assert_eq!(selection.revision(), submitted, "pruning is maintenance, not a user edit");
        assert!(!selection.retain_ids(&["b".to_string(), "c".to_string()]), "nothing left to drop");
        assert!(selection.clear_if_revision(submitted), "the completed action still clears");
    }

    #[test]
    fn selection_retain_ids_leaves_filter_mode_alone() {
        let mut selection = text_selection();
        selection.select_all_matches("input:input_a".to_string());
        selection.toggle("b".to_string());
        assert!(!selection.retain_ids(&["a".to_string()]));
        assert!(!selection.is_selected(&"b".to_string()), "the exclusion still counts in filter mode");
    }

    #[test]
    fn selection_clears_when_the_filter_changes() {
        let mut selection = text_selection();
        selection.select_all_matches("input:input_a".to_string());
        // A stale snapshot never yields the old filter as a target.
        assert_eq!(selection.target(&"input:input_b".to_string()), SelectionTarget::Ids(Vec::new()));
        selection.clear();
        assert!(!selection.is_all_matches());
        assert_eq!(selection.selected_ids().len(), 0);
        assert_eq!(selection.target(&"input:input_b".to_string()), SelectionTarget::Ids(Vec::new()));
    }
}
