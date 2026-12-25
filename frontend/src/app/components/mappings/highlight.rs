//! Colours for mapping and template files: YAML with mapper scripts and filters inside. The scan
//! works on one line at a time and never fails, so half-typed text keeps its colours.

use std::ops::Range;

/// Text behind this column stays plain, so a very long line cannot slow down typing.
const MAX_COLUMN: usize = 2_000;

const RESERVED: &[&str] = &["map", "match", "for_each", "and", "or", "not"];
const VALUES: &[&str] = &["null", "true", "false"];
const OPERATORS: &str = "=~|<>+*";

/// Field names of the filter grammar, lower case; a name matches in any case.
const FILTER_FIELDS: &[&str] = &[
    "group", "title", "name", "url", "input", "type", "caption", "genre", "chno", "quality", "year", "rating", "votes",
    "epgid",
];
const FILTER_RESERVED: &[&str] = &["and", "or", "not"];
const FILTER_OPERATORS: &[&str] = &["contains", "startswith", "in", "is"];
const FILTER_VALUES: &[&str] = &["empty", "live", "vod", "movie", "series", "true", "false"];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TokenKind {
    Plain,
    Comment,
    Key,
    Text,
    Template,
    Field,
    Function,
    Reserved,
    Value,
    Number,
    Operator,
}

impl TokenKind {
    pub const fn class(self) -> &'static str {
        match self {
            Self::Plain => "",
            Self::Comment => "tp__code-comment",
            Self::Key => "tp__code-key",
            Self::Text => "tp__code-text",
            Self::Template => "tp__code-template",
            Self::Field => "tp__code-field",
            Self::Function => "tp__code-function",
            Self::Reserved => "tp__code-reserved",
            Self::Value => "tp__code-value",
            Self::Number => "tp__code-number",
            Self::Operator => "tp__code-operator",
        }
    }
}

const fn is_word(byte: u8) -> bool { byte.is_ascii_alphanumeric() || byte == b'_' }

fn word_end(bytes: &[u8], start: usize) -> usize {
    bytes[start..].iter().position(|byte| !is_word(*byte)).map_or(bytes.len(), |len| start + len)
}

/// The end of a YAML key that starts the line, behind the indent and the list dashes.
fn yaml_key(line: &str) -> Option<Range<usize>> {
    let mut start = line.len() - line.trim_start().len();
    while line[start..].starts_with("- ") {
        let rest = &line[start + 2..];
        start = line.len() - rest.trim_start().len();
    }
    let bytes = line.as_bytes();
    let end = bytes[start..]
        .iter()
        .position(|byte| !(is_word(*byte) || matches!(byte, b'-' | b'.')))
        .map_or(line.len(), |len| start + len);
    let closes = bytes.get(end) == Some(&b':') && bytes.get(end + 1).is_none_or(u8::is_ascii_whitespace);
    (end > start && closes).then_some(start..end)
}

/// The end of a quoted text. Double quotes know the backslash, single quotes are doubled in YAML. In a filter the
/// backslash only counts before a quote.
fn quoted_end(bytes: &[u8], start: usize, mode: Mode) -> usize {
    let quote = bytes[start];
    let mut at = start + 1;
    while at < bytes.len() {
        let escapes = mode == Mode::Lines || bytes.get(at + 1) == Some(&quote);
        if bytes[at] == b'\\' && quote == b'"' && escapes {
            at += 2;
        } else if bytes[at] == quote {
            return at + 1;
        } else {
            at += 1;
        }
    }
    bytes.len()
}

/// The end of a plugin identifier part at `start` (word characters and dashes).
fn plugin_ident_end(bytes: &[u8], start: usize) -> usize {
    bytes[start..].iter().position(|byte| !(is_word(*byte) || *byte == b'-')).map_or(bytes.len(), |len| start + len)
}

/// The end of the `plugin.<id>.<fn>` name whose `plugin` word ends at `word_end`, if an id follows.
fn plugin_call_end(bytes: &[u8], word_end: usize) -> Option<usize> {
    if bytes.get(word_end) != Some(&b'.') {
        return None;
    }
    let id_end = plugin_ident_end(bytes, word_end + 1);
    if id_end == word_end + 1 {
        return None;
    }
    if bytes.get(id_end) == Some(&b'.') {
        let fn_end = plugin_ident_end(bytes, id_end + 1);
        if fn_end > id_end + 1 {
            return Some(fn_end);
        }
    }
    Some(id_end)
}

/// The end of a `!template!` reference at `start`.
fn template_end(bytes: &[u8], start: usize) -> Option<usize> {
    let end = bytes[start + 1..].iter().position(|byte| !(is_word(*byte) || *byte == b'-'))? + start + 1;
    (end > start + 1 && bytes[end] == b'!').then_some(end + 1)
}

struct Tokens(Vec<(TokenKind, Range<usize>)>);

impl Tokens {
    fn push(&mut self, kind: TokenKind, range: Range<usize>) {
        if range.is_empty() {
            return;
        }
        match self.0.last_mut() {
            Some((last, span)) if *last == kind && span.end == range.start => span.end = range.end,
            _ => self.0.push((kind, range)),
        }
    }

    /// A quoted text, with the templates in it marked.
    fn push_text(&mut self, bytes: &[u8], range: Range<usize>) {
        let mut from = range.start;
        let mut at = range.start;
        while at < range.end {
            match (bytes[at] == b'!').then(|| template_end(&bytes[..range.end], at)).flatten() {
                Some(end) => {
                    self.push(TokenKind::Text, from..at);
                    self.push(TokenKind::Template, at..end);
                    from = end;
                    at = end;
                }
                None => at += 1,
            }
        }
        self.push(TokenKind::Text, from..range.end);
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Mode {
    Lines,
    Filter,
}

/// Splits one line into coloured spans. The spans are in order and cover the whole line.
pub fn tokens(line: &str) -> Vec<(TokenKind, Range<usize>)> { scan(line, Mode::Lines) }

/// Splits one bare filter line into coloured spans: no YAML key and no comment, because the
/// filter grammar has neither. The spans are in order and cover the whole line.
pub fn filter_tokens(line: &str) -> Vec<(TokenKind, Range<usize>)> { scan(line, Mode::Filter) }

fn scan(line: &str, mode: Mode) -> Vec<(TokenKind, Range<usize>)> {
    let limit = line.char_indices().nth(MAX_COLUMN).map_or(line.len(), |(at, _)| at);
    let bytes = &line.as_bytes()[..limit];
    let reserved: &[&str] = if mode == Mode::Filter { FILTER_RESERVED } else { RESERVED };
    let mut out = Tokens(Vec::new());
    let mut at = 0;
    if mode == Mode::Lines {
        if let Some(key) = yaml_key(&line[..limit]) {
            out.push(TokenKind::Plain, 0..key.start);
            at = key.end;
            out.push(TokenKind::Key, key);
        }
    }
    while at < bytes.len() {
        let byte = bytes[at];
        let opens = at == 0 || bytes[at - 1].is_ascii_whitespace() || b"([{,:=~".contains(&bytes[at - 1]);
        let (kind, end) = match byte {
            b'#' if mode == Mode::Lines && (at == 0 || bytes[at - 1].is_ascii_whitespace()) => {
                (TokenKind::Comment, bytes.len())
            }
            b'"' => {
                let end = quoted_end(bytes, at, mode).min(bytes.len());
                out.push_text(bytes, at..end);
                at = end;
                continue;
            }
            b'\'' if mode == Mode::Lines && opens => {
                let end = quoted_end(bytes, at, mode);
                out.push_text(bytes, at..end);
                at = end;
                continue;
            }
            b'!' => match template_end(bytes, at) {
                Some(end) => (TokenKind::Template, end),
                None if mode == Mode::Filter && bytes.get(at + 1) == Some(&b'=') => (TokenKind::Operator, at + 2),
                None => (TokenKind::Plain, at + 1),
            },
            b'@' if bytes.get(at + 1).is_some_and(|next| is_word(*next)) => (TokenKind::Field, word_end(bytes, at + 1)),
            _ if is_word(byte) => {
                let end = word_end(bytes, at);
                let word = &line[at..end];
                if mode == Mode::Filter && word.eq_ignore_ascii_case("plugin") {
                    if let Some(call_end) = plugin_call_end(bytes, end) {
                        out.push(TokenKind::Function, at..call_end);
                        at = call_end;
                        continue;
                    }
                }
                let in_filter = mode == Mode::Filter;
                let kind = if in_filter && FILTER_FIELDS.iter().any(|name| word.eq_ignore_ascii_case(name)) {
                    TokenKind::Field
                } else if reserved.iter().any(|name| word.eq_ignore_ascii_case(name)) {
                    TokenKind::Reserved
                } else if in_filter && FILTER_OPERATORS.iter().any(|name| word.eq_ignore_ascii_case(name)) {
                    TokenKind::Operator
                } else if (!in_filter && VALUES.contains(&word))
                    || (in_filter && FILTER_VALUES.iter().any(|name| word.eq_ignore_ascii_case(name)))
                {
                    TokenKind::Value
                } else if word.bytes().all(|byte| byte.is_ascii_digit()) {
                    TokenKind::Number
                } else if bytes.get(end) == Some(&b'(') {
                    TokenKind::Function
                } else {
                    TokenKind::Plain
                };
                (kind, end)
            }
            _ if OPERATORS.as_bytes().contains(&byte) => (TokenKind::Operator, at + 1),
            _ => (TokenKind::Plain, at + 1),
        };
        out.push(kind, at..end);
        at = end;
    }
    out.push(TokenKind::Plain, limit..line.len());
    out.0
}

#[cfg(test)]
mod tests {
    use super::{filter_tokens, tokens, TokenKind, MAX_COLUMN};

    fn marked(line: &str) -> Vec<(TokenKind, &str)> {
        tokens(line)
            .into_iter()
            .filter(|(kind, _)| *kind != TokenKind::Plain)
            .map(|(kind, at)| (kind, &line[at]))
            .collect()
    }

    fn marked_filter(line: &str) -> Vec<(TokenKind, &str)> {
        filter_tokens(line)
            .into_iter()
            .filter(|(kind, _)| *kind != TokenKind::Plain)
            .map(|(kind, at)| (kind, &line[at]))
            .collect()
    }

    #[test]
    fn yaml_lines_mark_the_key_the_template_and_the_comment() {
        assert_eq!(
            marked("  - filter: 'Group ~ \"!DE!\"' # note"),
            vec![
                (TokenKind::Key, "filter"),
                (TokenKind::Text, "'Group ~ \""),
                (TokenKind::Template, "!DE!"),
                (TokenKind::Text, "\"'"),
                (TokenKind::Comment, "# note"),
            ]
        );
        assert_eq!(marked("url: http://host/a#b"), vec![(TokenKind::Key, "url")], "a # inside a word is no comment");
        assert_eq!(
            marked("match_as_ascii: true"),
            vec![(TokenKind::Key, "match_as_ascii"), (TokenKind::Value, "true")]
        );
    }

    #[test]
    fn script_lines_mark_fields_functions_and_reserved_words() {
        assert_eq!(
            marked(r#"  @Name = concat(quality, " \"HD\"", 12)"#),
            vec![
                (TokenKind::Field, "@Name"),
                (TokenKind::Operator, "="),
                (TokenKind::Function, "concat"),
                (TokenKind::Text, r#"" \"HD\"""#),
                (TokenKind::Number, "12"),
            ]
        );
        assert_eq!(
            marked("result = map x { _ => null }"),
            vec![
                (TokenKind::Operator, "="),
                (TokenKind::Reserved, "map"),
                (TokenKind::Operator, "=>"),
                (TokenKind::Value, "null"),
            ]
        );
    }

    #[test]
    fn spans_cover_every_line_without_a_gap() {
        let long = "\u{e4}\"x\" ".repeat(MAX_COLUMN);
        for line in [
            "",
            "\"open",
            "\"end\\",
            "'",
            "!",
            "!a",
            "@",
            "- - k: \u{1f600} '\u{e9}' !x-y!",
            "#",
            "it's \u{4e2d}\u{6587}(",
            &long,
        ] {
            let mut at = 0;
            for (_, span) in tokens(line) {
                assert_eq!(span.start, at, "{line:.40}");
                assert!(line.is_char_boundary(span.end), "{line:.40}");
                at = span.end;
            }
            assert_eq!(at, line.len(), "{line:.40}");
        }
    }

    #[test]
    fn filter_lines_mark_fields_operators_and_keywords() {
        assert_eq!(
            marked_filter(r#"Group ~ "Sports" AND Chno >= 5"#),
            vec![
                (TokenKind::Field, "Group"),
                (TokenKind::Operator, "~"),
                (TokenKind::Text, r#""Sports""#),
                (TokenKind::Reserved, "AND"),
                (TokenKind::Field, "Chno"),
                (TokenKind::Operator, ">="),
                (TokenKind::Number, "5"),
            ]
        );
        assert_eq!(
            marked_filter(r#"gRoUp != "x" or NOT epgid IS NOT EMPTY"#),
            vec![
                (TokenKind::Field, "gRoUp"),
                (TokenKind::Operator, "!="),
                (TokenKind::Text, r#""x""#),
                (TokenKind::Reserved, "or"),
                (TokenKind::Reserved, "NOT"),
                (TokenKind::Field, "epgid"),
                (TokenKind::Operator, "IS"),
                (TokenKind::Reserved, "NOT"),
                (TokenKind::Value, "EMPTY"),
            ]
        );
        assert_eq!(
            marked_filter(r#"Name contains "News" OR Genre in ["Sport", "Live"]"#),
            vec![
                (TokenKind::Field, "Name"),
                (TokenKind::Operator, "contains"),
                (TokenKind::Text, r#""News""#),
                (TokenKind::Reserved, "OR"),
                (TokenKind::Field, "Genre"),
                (TokenKind::Operator, "in"),
                (TokenKind::Text, r#""Sport""#),
                (TokenKind::Text, r#""Live""#),
            ]
        );
        assert_eq!(
            marked_filter(r#"Caption startswith "DE:""#),
            vec![(TokenKind::Field, "Caption"), (TokenKind::Operator, "startswith"), (TokenKind::Text, r#""DE:""#),]
        );
        assert_eq!(
            marked_filter("Type = live"),
            vec![(TokenKind::Field, "Type"), (TokenKind::Operator, "="), (TokenKind::Value, "live")]
        );
        assert_eq!(marked_filter("Grou = \"x\""), vec![(TokenKind::Operator, "="), (TokenKind::Text, r#""x""#)]);
    }

    #[test]
    fn filter_lines_have_no_yaml_key_and_no_comment() {
        assert_eq!(marked_filter("Group: x"), vec![(TokenKind::Field, "Group")]);
        assert_eq!(marked_filter("# just a note"), Vec::<(TokenKind, &str)>::new());
        assert_eq!(
            marked_filter(r#"Name = "a#b" # note"#),
            vec![(TokenKind::Field, "Name"), (TokenKind::Operator, "="), (TokenKind::Text, r#""a#b""#)]
        );
        assert_eq!(marked("filter: x # note"), vec![(TokenKind::Key, "filter"), (TokenKind::Comment, "# note")]);
    }

    #[test]
    fn filter_lines_mark_templates_and_escaped_quotes() {
        assert_eq!(
            marked_filter(r#"Group ~ "!DE!.*""#),
            vec![
                (TokenKind::Field, "Group"),
                (TokenKind::Operator, "~"),
                (TokenKind::Text, "\""),
                (TokenKind::Template, "!DE!"),
                (TokenKind::Text, r#".*""#),
            ]
        );
        assert_eq!(
            marked_filter(r#"Name = "a\"b !X! c""#),
            vec![
                (TokenKind::Field, "Name"),
                (TokenKind::Operator, "="),
                (TokenKind::Text, r#""a\"b "#),
                (TokenKind::Template, "!X!"),
                (TokenKind::Text, r#" c""#),
            ]
        );
        // The filter knows no escaped backslash: the second one belongs to the quote after it.
        assert_eq!(
            marked_filter(r#"Name = "\\"" OR Group = "x""#),
            vec![
                (TokenKind::Field, "Name"),
                (TokenKind::Operator, "="),
                (TokenKind::Text, r#""\\"""#),
                (TokenKind::Reserved, "OR"),
                (TokenKind::Field, "Group"),
                (TokenKind::Operator, "="),
                (TokenKind::Text, r#""x""#),
            ]
        );
        assert_eq!(
            marked_filter("Group ~ !DE!"),
            vec![(TokenKind::Field, "Group"), (TokenKind::Operator, "~"), (TokenKind::Template, "!DE!")]
        );
        assert_eq!(
            marked_filter(r#"Name = "open"#),
            vec![(TokenKind::Field, "Name"), (TokenKind::Operator, "="), (TokenKind::Text, r#""open"#)]
        );
    }

    #[test]
    fn filter_lines_mark_plugin_calls() {
        assert_eq!(
            marked_filter(r#"plugin.my-id.my_fn("a", 12, true)"#),
            vec![
                (TokenKind::Function, "plugin.my-id.my_fn"),
                (TokenKind::Text, r#""a""#),
                (TokenKind::Number, "12"),
                (TokenKind::Value, "true"),
            ]
        );
        assert_eq!(marked_filter("plugin.my-id.my_fn("), vec![(TokenKind::Function, "plugin.my-id.my_fn")]);
        assert_eq!(marked_filter("plugin.my-id"), vec![(TokenKind::Function, "plugin.my-id")]);
        assert_eq!(marked_filter("plugin."), Vec::<(TokenKind, &str)>::new());
        assert_eq!(marked_filter("plugin"), Vec::<(TokenKind, &str)>::new());
    }

    #[test]
    fn filter_spans_cover_every_line_without_a_gap() {
        assert_eq!(filter_tokens("").len(), 0);
        assert_eq!(
            marked_filter("Name = 'foo' OR Group = null"),
            vec![
                (TokenKind::Field, "Name"),
                (TokenKind::Operator, "="),
                (TokenKind::Reserved, "OR"),
                (TokenKind::Field, "Group"),
                (TokenKind::Operator, "=")
            ]
        );
        let long_filter = "Group ~ \"Sports\" AND Chno >= 5 OR ".repeat(600);
        assert!(long_filter.len() >= 20_000);
        let long = "\u{e4}\"x\" ".repeat(MAX_COLUMN);
        for line in [
            "",
            "\"open",
            "\"end\\",
            "'",
            "!",
            "!=",
            "!a",
            "@",
            "Group: x",
            "# note",
            "plugin.",
            "plugin.foo(",
            "plugin.foo.bar(\"a\"",
            "Chno >=",
            "Group ~ \"!DE!\" AND (",
            "it's \u{4e2d}\u{6587}(",
            &long,
            &long_filter,
        ] {
            let spans = filter_tokens(line);
            let mut joined = String::with_capacity(line.len());
            let mut at = 0;
            for (kind, span) in spans {
                assert_ne!(kind, TokenKind::Key, "{line:.40}");
                assert_ne!(kind, TokenKind::Comment, "{line:.40}");
                assert_eq!(span.start, at, "{line:.40}");
                assert!(line.is_char_boundary(span.end), "{line:.40}");
                joined.push_str(&line[span.clone()]);
                at = span.end;
            }
            assert_eq!(at, line.len(), "{line:.40}");
            assert_eq!(joined, line, "{line:.40}");
        }
    }
}
