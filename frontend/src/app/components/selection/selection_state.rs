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
}

impl<I, F> Selection<I, F>
where
    I: Clone + Eq + std::hash::Hash,
    F: Clone + PartialEq,
{
    /// An empty selection with no ids.
    pub fn new() -> Self { Self { mode: SelectionMode::Ids(HashSet::new()) } }

    /// Whether the mode selects every filter match.
    pub fn is_all_matches(&self) -> bool { matches!(self.mode, SelectionMode::AllMatches { .. }) }

    /// Whether `id` is selected. In filter mode every row counts as
    /// selected except the excluded ones.
    pub fn is_selected(&self, id: &I) -> bool {
        match &self.mode {
            SelectionMode::Ids(ids) => ids.contains(id),
            SelectionMode::AllMatches { excluded, .. } => !excluded.contains(id),
        }
    }

    /// How many entries the selection covers. `total_matches` is the
    /// server-side count for the current filter.
    pub fn selected_count(&self, total_matches: u64) -> u64 {
        match &self.mode {
            SelectionMode::Ids(ids) => ids.len() as u64,
            SelectionMode::AllMatches { excluded, .. } => total_matches.saturating_sub(excluded.len() as u64),
        }
    }

    /// Toggles one row.
    pub fn toggle(&mut self, id: I) {
        match &mut self.mode {
            SelectionMode::Ids(ids) => {
                if !ids.insert(id.clone()) {
                    ids.remove(&id);
                }
            }
            SelectionMode::AllMatches { excluded, .. } => {
                if !excluded.insert(id.clone()) {
                    excluded.remove(&id);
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
                        excluded.insert(id.clone());
                    } else {
                        excluded.remove(id);
                    }
                }
            }
        }
    }

    /// Switches to filter mode: every entry matching `filter` counts as
    /// selected.
    pub fn select_all_matches(&mut self, filter: F) {
        self.mode = SelectionMode::AllMatches { filter, excluded: HashSet::new() };
    }

    /// Drops every selection. Callers invoke this when the filter changes,
    /// so a stale filter snapshot can never drive an action.
    pub fn clear(&mut self) { self.mode = SelectionMode::Ids(HashSet::new()); }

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

    fn text_selection() -> Selection<String, String> { Selection::new() }

    #[test]
    fn selection_toggle_adds_and_removes_ids() {
        let mut selection = text_selection();
        assert!(!selection.is_selected(&"a".to_string()));
        selection.toggle("a".to_string());
        assert!(selection.is_selected(&"a".to_string()));
        assert_eq!(selection.selected_count(10), 1);
        selection.toggle("a".to_string());
        assert!(!selection.is_selected(&"a".to_string()));
        assert_eq!(selection.selected_count(10), 0);
    }

    #[test]
    fn selection_page_selects_and_deselects_the_whole_page() {
        let mut selection = text_selection();
        let page = vec!["a".to_string(), "b".to_string(), "c".to_string()];
        assert!(!selection.page_all_selected(&page));
        selection.toggle_page(&page);
        assert!(selection.page_all_selected(&page));
        assert_eq!(selection.selected_count(10), 3);
        selection.toggle("d".to_string());
        assert_eq!(selection.selected_count(10), 4);
        selection.toggle_page(&page);
        assert!(!selection.page_all_selected(&page));
        assert_eq!(selection.selected_ids(), vec!["d".to_string()]);
        assert_eq!(selection.selected_count(10), 1);
    }

    #[test]
    fn selection_all_matches_yields_the_filter_not_ids() {
        let mut selection = text_selection();
        selection.toggle("a".to_string());
        selection.select_all_matches("input:input_a".to_string());
        assert!(selection.is_all_matches());
        assert_eq!(selection.selected_count(42), 42);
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
        assert_eq!(selection.selected_count(42), 41);
        selection.toggle("b".to_string());
        assert!(selection.is_selected(&"b".to_string()));
        assert_eq!(selection.selected_count(42), 42);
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

    #[test]
    fn selection_clears_when_the_filter_changes() {
        let mut selection = text_selection();
        selection.select_all_matches("input:input_a".to_string());
        // A stale snapshot never yields the old filter as a target.
        assert_eq!(selection.target(&"input:input_b".to_string()), SelectionTarget::Ids(Vec::new()));
        selection.clear();
        assert!(!selection.is_all_matches());
        assert_eq!(selection.selected_count(42), 0);
        assert_eq!(selection.target(&"input:input_b".to_string()), SelectionTarget::Ids(Vec::new()));
    }
}
