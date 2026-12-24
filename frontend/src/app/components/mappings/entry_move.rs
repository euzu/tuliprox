//! Moves one mapping or template from one config file to another as text, so its comments and
//! its spelling stay. The result is parsed again and compared; anything the line scan does not
//! understand (flow style, anchors used elsewhere) is refused instead of guessed.

use super::logic::file_entry_names;
use crate::services::ConfigFilesKind;
use serde_json::Value;

/// The new texts of the two files.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MovedEntry {
    pub from_text: String,
    pub to_text: String,
}

const fn list_path(kind: ConfigFilesKind) -> &'static [&'static str] {
    match kind {
        ConfigFilesKind::Mapping => &["mappings", "mapping"],
        ConfigFilesKind::Template => &["templates"],
    }
}

const fn name_key(kind: ConfigFilesKind) -> &'static str {
    match kind {
        ConfigFilesKind::Mapping => "id",
        ConfigFilesKind::Template => "name",
    }
}

fn indent_of(line: &str) -> usize { line.len() - line.trim_start_matches(' ').len() }

/// Neither empty nor only a comment.
fn has_content(line: &str) -> bool {
    let text = line.trim();
    !text.is_empty() && !text.starts_with('#')
}

fn is_item(line: &str) -> bool {
    let text = line.trim_start_matches(' ');
    text == "-" || text.starts_with("- ")
}

/// The part after `key:` when the line is this key.
fn value_after_key<'a>(line: &'a str, key: &str) -> Option<&'a str> {
    let rest = line.trim_start_matches(' ').strip_prefix(key)?.strip_prefix(':')?;
    (rest.is_empty() || rest.starts_with(' ')).then_some(rest)
}

fn without_comment(value: &str) -> &str {
    let value = value.trim();
    if value.starts_with('#') {
        ""
    } else {
        value.split_once(" #").map_or(value, |(value, _)| value).trim_end()
    }
}

/// The list of a file: the line of its key and the line range of every entry.
#[derive(Debug, PartialEq, Eq)]
struct EntryList {
    key_line: usize,
    key_indent: usize,
    item_indent: Option<usize>,
    /// Start (leading comments included) and end (exclusive) of every entry.
    items: Vec<(usize, usize)>,
}

fn find_key(lines: &[&str], range: std::ops::Range<usize>, key: &str) -> Option<usize> {
    let first = range.clone().find(|index| has_content(lines[*index]))?;
    let indent = indent_of(lines[first]);
    range
        .take_while(|index| !has_content(lines[*index]) || indent_of(lines[*index]) >= indent)
        .find(|index| indent_of(lines[*index]) == indent && value_after_key(lines[*index], key).is_some())
}

fn find_list(lines: &[&str], path: &[&str]) -> Option<EntryList> {
    let mut start = 0;
    let mut key_line = 0;
    for (depth, key) in path.iter().enumerate() {
        key_line = find_key(lines, start..lines.len(), key)?;
        if depth > 0 && indent_of(lines[key_line]) == 0 {
            return None;
        }
        let value = without_comment(value_after_key(lines[key_line], key)?);
        let is_last = depth + 1 == path.len();
        if !(value.is_empty() || (is_last && value == "[]")) {
            return None;
        }
        start = key_line + 1;
    }
    let key_indent = indent_of(lines[key_line]);
    let mut list = EntryList { key_line, key_indent, item_indent: None, items: Vec::new() };
    let Some(first) = (start..lines.len()).find(|index| has_content(lines[*index])) else { return Some(list) };
    let item_indent = indent_of(lines[first]);
    if !is_item(lines[first]) || item_indent < key_indent {
        return Some(list);
    }
    list.item_indent = Some(item_indent);
    let end = (first..lines.len())
        .find(|index| {
            has_content(lines[*index])
                && (indent_of(lines[*index]) < item_indent
                    || (indent_of(lines[*index]) == item_indent && !is_item(lines[*index])))
        })
        .unwrap_or(lines.len());
    let starts: Vec<usize> = (first..end)
        .filter(|index| has_content(lines[*index]) && indent_of(lines[*index]) == item_indent)
        .map(|index| {
            // Comments right above an entry belong to it.
            let mut start_line = index;
            while start_line > start
                && lines[start_line - 1].trim_start().starts_with('#')
                && indent_of(lines[start_line - 1]) <= item_indent
            {
                start_line -= 1;
            }
            start_line
        })
        .collect();
    list.items = starts
        .iter()
        .enumerate()
        .map(|(position, begin)| {
            let mut stop = starts.get(position + 1).copied().unwrap_or(end);
            // Empty lines and comments that follow the entry on the outside stay where they are.
            while stop > begin + 1
                && !has_content(lines[stop - 1])
                && (lines[stop - 1].trim().is_empty() || indent_of(lines[stop - 1]) <= item_indent)
            {
                stop -= 1;
            }
            (*begin, stop)
        })
        .collect();
    Some(list)
}

fn shift_line(line: &str, from: usize, to: usize) -> String {
    if line.trim().is_empty() {
        return line.to_string();
    }
    let indent = indent_of(line);
    let text = &line[indent..];
    format!("{}{text}", " ".repeat((indent + to).saturating_sub(from)))
}

fn join_lines(lines: &[String]) -> String {
    let mut text = lines.join("\n");
    if !text.is_empty() && !text.ends_with('\n') {
        text.push('\n');
    }
    text
}

/// Writes the value of the list key: `[]` for an empty list, nothing when entries follow.
fn with_list_value(line: &str, key: &str, empty: bool) -> String {
    let indent = indent_of(line);
    let rest = value_after_key(line, key).unwrap_or_default();
    let comment = rest.find('#').map(|at| format!(" {}", &rest[at..])).unwrap_or_default();
    format!("{}{key}:{}{comment}", " ".repeat(indent), if empty { " []" } else { "" })
}

fn parse(text: &str) -> Option<Value> {
    if text.lines().any(has_content) {
        shared::utils::yaml_from_str::<Value>(text).ok()
    } else {
        Some(Value::Null)
    }
}

/// Splits a parsed file into its entries and everything else.
fn split_entries(mut value: Value, path: &[&str]) -> Option<(Vec<Value>, Value)> {
    let mut node = &mut value;
    for key in path {
        node = node.get_mut(key)?;
    }
    let entries = match node.take() {
        Value::Array(entries) => entries,
        Value::Null => Vec::new(),
        _ => return None,
    };
    Some((entries, value))
}

/// Moves the entry `name` from `from_text` to the end of the list in `to_text`. An empty
/// `to_text` becomes a new file. `None` when the texts can not be changed safely.
pub fn move_entry(kind: ConfigFilesKind, from_text: &str, to_text: &str, name: &str) -> Option<MovedEntry> {
    let path = list_path(kind);
    let list_key = path[path.len() - 1];
    let (from_entries, from_rest) = split_entries(parse(from_text)?, path)?;
    // The offered names keep the spelling of the text, a parsed `0x2A` would be a number.
    let names = file_entry_names(kind, from_text);
    let index = if names.len() == from_entries.len() {
        names.iter().position(|known| known == name)
    } else {
        from_entries.iter().position(|entry| entry.get(name_key(kind)).and_then(Value::as_str) == Some(name))
    }?;

    let from_lines: Vec<&str> = from_text.lines().collect();
    let from_list = find_list(&from_lines, path)?;
    if from_list.items.len() != from_entries.len() {
        return None;
    }
    let (start, end) = from_list.items[index];
    let from_indent = from_list.item_indent?;
    let mut new_from: Vec<String> = from_lines.iter().map(|line| (*line).to_string()).collect();
    let block: Vec<String> = new_from.drain(start..end).collect();
    if from_entries.len() == 1 {
        new_from[from_list.key_line] = with_list_value(from_lines[from_list.key_line], list_key, true);
    }

    let new_file = !to_text.lines().any(has_content);
    let mut new_to: Vec<String> = to_text.lines().map(str::to_string).collect();
    if new_file {
        for (depth, key) in path.iter().enumerate() {
            new_to.push(format!("{}{key}:", "  ".repeat(depth)));
        }
    }
    let base_text = join_lines(&new_to);
    let to_lines: Vec<&str> = base_text.lines().collect();
    let to_list = find_list(&to_lines, path)?;
    let (to_entries, to_rest) = split_entries(parse(&base_text)?, path)?;
    if to_list.items.len() != to_entries.len() {
        return None;
    }
    let to_indent = to_list.item_indent.unwrap_or(to_list.key_indent + 2);
    let insert_at = to_list.items.last().map_or(to_list.key_line + 1, |(_, end)| *end);
    if to_list.items.is_empty() {
        new_to[to_list.key_line] = with_list_value(to_lines[to_list.key_line], list_key, false);
    }
    let shifted: Vec<String> = block.iter().map(|line| shift_line(line, from_indent, to_indent)).collect();
    new_to.splice(insert_at..insert_at, shifted);

    let moved = MovedEntry { from_text: join_lines(&new_from), to_text: join_lines(&new_to) };
    let mut expected_from = from_entries;
    let entry = expected_from.remove(index);
    let mut expected_to = to_entries;
    expected_to.push(entry);
    let from_ok = split_entries(parse(&moved.from_text)?, path)? == (expected_from, from_rest);
    let to_ok = split_entries(parse(&moved.to_text)?, path)? == (expected_to, to_rest);
    (from_ok && to_ok).then_some(moved)
}

#[cfg(test)]
mod tests {
    use super::*;

    const TWO: &str = "# my rules\nmappings:\n  templates:\n    - name: q\n      value: HD\n  mapping:\n    # first\n    - id: one\n      mapper:\n        - filter: 'Name ~ \"a\"'\n          script: |\n            # inside\n            @Name = \"x\"\n\n    # second\n    # still second\n    - id: two # note\n      match_as_ascii: true\n\n# end\n";

    fn mapping(from: &str, to: &str, name: &str) -> Option<MovedEntry> {
        move_entry(ConfigFilesKind::Mapping, from, to, name)
    }

    #[test]
    fn an_entry_with_a_number_as_its_name_moves() {
        let moved = mapping("mappings:\n  mapping:\n    - id: 0x2A\n    - id: b\n", "", "0x2A").expect("moved");
        assert_eq!(moved.from_text, "mappings:\n  mapping:\n    - id: b\n");
        assert_eq!(moved.to_text, "mappings:\n  mapping:\n    - id: 0x2A\n");
        let template = "templates:\n  - name: 42\n    value: a\n";
        let moved = move_entry(ConfigFilesKind::Template, template, "", "42").expect("moved");
        assert_eq!(moved.to_text, template);
    }

    #[test]
    fn an_entry_moves_to_a_new_file_with_its_comments() {
        let moved = mapping(TWO, "", "two").expect("moved");
        assert_eq!(
            moved.to_text,
            "mappings:\n  mapping:\n    # second\n    # still second\n    - id: two # note\n      match_as_ascii: true\n"
        );
        assert!(!moved.from_text.contains("second"));
        assert!(moved.from_text.ends_with("            @Name = \"x\"\n\n\n# end\n"), "{}", moved.from_text);
    }

    #[test]
    fn a_script_keeps_its_indentation_in_a_list_with_another_indent() {
        let to = "mappings:\n    mapping:\n    - id: other\n\n# tail\n";
        let moved = mapping(TWO, to, "one").expect("moved");
        assert_eq!(
            moved.to_text,
            "mappings:\n    mapping:\n    - id: other\n    # first\n    - id: one\n      mapper:\n        - filter: 'Name ~ \"a\"'\n          script: |\n            # inside\n            @Name = \"x\"\n\n# tail\n"
        );
        let to = "mappings:\n  mapping:\n  - id: other\n";
        let moved = mapping(TWO, to, "one").expect("moved");
        assert!(
            moved.to_text.ends_with("        script: |\n          # inside\n          @Name = \"x\"\n"),
            "{}",
            moved.to_text
        );
    }

    #[test]
    fn the_last_entry_leaves_an_empty_list() {
        let from = "mappings:\n  mapping: # all\n    - id: only\n";
        let moved = mapping(from, "", "only").expect("moved");
        assert_eq!(moved.from_text, "mappings:\n  mapping: [] # all\n");
        let back = mapping(&moved.to_text, &moved.from_text, "only").expect("moved back");
        assert_eq!(back.to_text, from);
    }

    #[test]
    fn templates_move_too() {
        let from = "templates:\n- name: a\n  value: 1\n- name: b\n  value:\n  - x\n  - y\n";
        let to = "templates:\n  - name: c\n    value: z\n";
        let moved = move_entry(ConfigFilesKind::Template, from, to, "b").expect("moved");
        assert_eq!(moved.from_text, "templates:\n- name: a\n  value: 1\n");
        assert_eq!(moved.to_text, "templates:\n  - name: c\n    value: z\n  - name: b\n    value:\n    - x\n    - y\n");
    }

    #[test]
    fn what_is_not_understood_is_refused() {
        assert_eq!(mapping("mappings: {mapping: [{id: one}, {id: two}]}\n", "", "one"), None);
        assert_eq!(mapping(TWO, "mappings:\n  mapping: [{id: x}]\n", "one"), None);
        assert_eq!(mapping(TWO, "", "missing"), None);
        assert_eq!(mapping("mappings:\n  mapping:\n    - id: [\n", "", "one"), None);
        let anchored = "mappings:\n  mapping:\n    - id: one\n      mapper: &m\n        - filter: a\n          script: b\n    - id: two\n      mapper: *m\n";
        assert_eq!(mapping(anchored, "", "one"), None, "the other entry still needs the anchor");
        assert_eq!(mapping(anchored, "", "two"), None);
    }
}
