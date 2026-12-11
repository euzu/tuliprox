/// Line of a batch CSV file (right after the header) whose fields may be double-quoted (RFC 4180).
/// A file without it is read as plain separated text, so quotes in older files stay literal
/// characters. Writing the whole file always adds the marker, which migrates an older file to
/// the quoted format.
pub const QUOTED_FIELDS_MARKER: &str = "#!quoted-fields";

/// Whether the line is the quoted-fields marker of a batch CSV file.
pub fn has_quoted_fields_marker(line: &str) -> bool { line.trim_end() == QUOTED_FIELDS_MARKER }

/// Splits one CSV row into its unescaped fields.
///
/// A quote opens a quoted field only at the start of a field, and `""` inside quotes is a literal
/// quote. A row with an unterminated quote is split as plain text, so rows written before quoting
/// existed still load. With `quoted` unset every quote stays a literal character.
pub fn split_csv_line(line: &str, separator: char, quoted: bool) -> Vec<String> {
    if !quoted {
        return line.split(separator).map(ToString::to_string).collect();
    }
    let mut fields = Vec::new();
    let mut current = String::new();
    let mut chars = line.chars().peekable();
    let mut in_quotes = false;
    while let Some(ch) = chars.next() {
        if in_quotes {
            if ch == '"' {
                if chars.peek() == Some(&'"') {
                    current.push('"');
                    chars.next();
                } else {
                    in_quotes = false;
                }
            } else {
                current.push(ch);
            }
        } else if ch == '"' && current.is_empty() {
            in_quotes = true;
        } else if ch == separator {
            fields.push(std::mem::take(&mut current));
        } else {
            current.push(ch);
        }
    }
    if in_quotes {
        return line.split(separator).map(ToString::to_string).collect();
    }
    fields.push(current);
    fields
}

#[cfg(test)]
mod tests {
    use super::{has_quoted_fields_marker, split_csv_line, QUOTED_FIELDS_MARKER};

    #[test]
    fn split_csv_line_keeps_quoted_separators_and_unescapes_quotes() {
        assert_eq!(split_csv_line(r#"a;"p;w""d";"x""y""#, ';', true), vec!["a", r#"p;w"d"#, r#"x"y"#]);
        assert_eq!(split_csv_line("a;b;", ';', true), vec!["a", "b", ""]);
    }

    #[test]
    fn split_csv_line_falls_back_to_plain_split_on_unterminated_quote() {
        assert_eq!(split_csv_line(r#"a;"b;c"#, ';', true), vec!["a", "\"b", "c"]);
    }

    #[test]
    fn split_csv_line_without_quoting_keeps_quotes_literal() {
        assert_eq!(split_csv_line(r#"a;"b;c""#, ';', false), vec!["a", "\"b", "c\""]);
        assert_eq!(split_csv_line("a;b;", ';', false), vec!["a", "b", ""]);
    }

    #[test]
    fn quoted_fields_marker_matches_only_the_marker_line() {
        assert!(has_quoted_fields_marker(QUOTED_FIELDS_MARKER));
        assert!(has_quoted_fields_marker("#!quoted-fields  "));
        assert!(!has_quoted_fields_marker("#!quoted-fields;x"));
        assert!(!has_quoted_fields_marker("#name;username"));
    }
}
