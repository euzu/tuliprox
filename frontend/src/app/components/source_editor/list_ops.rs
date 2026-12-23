//! List operations and checks shared by the target list editors.

use shared::{foundation::get_filter, model::PatternTemplate};

/// Move the item at `index` one step towards the front. A no-op at 0.
pub fn move_up<T>(items: &mut [T], index: usize) {
    if index > 0 && index < items.len() {
        items.swap(index, index - 1);
    }
}

/// Move the item at `index` one step towards the back. A no-op at the last index.
pub fn move_down<T>(items: &mut [T], index: usize) {
    if index + 1 < items.len() {
        items.swap(index, index + 1);
    }
}

/// Remove the item at `index`. A no-op when `index` is out of range.
pub fn delete_at<T>(items: &mut Vec<T>, index: usize) {
    if index < items.len() {
        items.remove(index);
    }
}

/// Save shape of a list field: an empty list is stored as `None`.
pub fn list_to_option<T>(items: Vec<T>) -> Option<Vec<T>> { (!items.is_empty()).then_some(items) }

/// Why a filter text cannot be used, with templates resolved by the same
/// shared code the backend prepare uses. An empty filter is invalid there,
/// so it reports an error too.
pub fn filter_error(filter: &str, templates: Option<&[PatternTemplate]>) -> Option<String> {
    get_filter(filter, templates).err().map(|err| err.to_string())
}

#[cfg(test)]
mod tests {
    use super::{delete_at, filter_error, list_to_option, move_down, move_up};
    use shared::model::{PatternTemplate, TemplateValue};

    fn three() -> Vec<&'static str> { vec!["a", "b", "c"] }

    #[test]
    fn move_up_at_first_item_is_noop_and_in_middle_swaps() {
        let mut items = three();
        move_up(&mut items, 0);
        assert_eq!(items, ["a", "b", "c"]);
        move_up(&mut items, 2);
        assert_eq!(items, ["a", "c", "b"]);
        move_up(&mut items, 9);
        assert_eq!(items, ["a", "c", "b"]);
    }

    #[test]
    fn move_down_at_last_item_is_noop_and_in_middle_swaps() {
        let mut items = three();
        move_down(&mut items, 2);
        assert_eq!(items, ["a", "b", "c"]);
        move_down(&mut items, 0);
        assert_eq!(items, ["b", "a", "c"]);
        move_down(&mut items, 9);
        assert_eq!(items, ["b", "a", "c"]);
    }

    #[test]
    fn delete_removes_exactly_the_indexed_item() {
        let mut items = three();
        delete_at(&mut items, 1);
        assert_eq!(items, ["a", "c"]);
        delete_at(&mut items, 5);
        assert_eq!(items, ["a", "c"]);
        delete_at(&mut items, 1);
        delete_at(&mut items, 0);
        assert_eq!(items.len(), 0);
    }

    #[test]
    fn empty_list_becomes_none() {
        assert_eq!(list_to_option(Vec::<String>::new()), None);
        let items = three();
        assert_eq!(list_to_option(items.clone()), Some(items));
    }

    #[test]
    fn filter_error_reports_empty_and_invalid_only() {
        assert!(filter_error("", None).is_some());
        assert!(filter_error("Group ~ \"^(\"", None).is_some());
        assert_eq!(filter_error("Group ~ \".*\"", None), None);
    }

    #[test]
    fn filter_error_resolves_templates() {
        let templates = vec![PatternTemplate {
            name: "GROUP_PATTERN".to_string(),
            value: TemplateValue::Single(".*".to_string()),
            placeholder: "!GROUP_PATTERN!".to_string(),
        }];
        assert_eq!(filter_error("Group ~ \"!GROUP_PATTERN!\"", Some(&templates)), None);
        let broken = vec![PatternTemplate {
            name: "GROUP_PATTERN".to_string(),
            value: TemplateValue::Single("^(".to_string()),
            placeholder: "!GROUP_PATTERN!".to_string(),
        }];
        assert!(filter_error("Group ~ \"!GROUP_PATTERN!\"", Some(&broken)).is_some());
    }
}
