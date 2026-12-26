use super::highlight::{filter_tokens, tokens, TokenKind};
use wasm_bindgen::{closure::Closure, JsCast};
use web_sys::{HtmlTextAreaElement, InputEvent, KeyboardEvent, ResizeObserver};
use yew::{
    classes, component, html, use_effect_with, use_memo, use_mut_ref, use_node_ref, use_state_eq, Callback, Html,
    NodeRef, Properties, TargetCast,
};

/// Only a window of lines around the visible ones is coloured. The window moves in steps, so
/// scrolling within a step renders nothing.
const WINDOW_STEP: usize = 40;
const WINDOW_LINES: usize = 240;
/// Steps of the window that are above and below the visible lines.
const WINDOW_SPARE_STEPS: usize = 3;

/// Asks the editor to place the cursor at a line and column; `seq` tells repeated asks apart.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CursorTarget {
    pub line: usize,
    pub column: usize,
    pub seq: u32,
}

/// The number of lines in `text`; an empty text has one line.
pub fn line_count(text: &str) -> usize { text.split('\n').count() }

/// The gutter numbers as one text: lines before the marked line, the marked line itself,
/// and the lines after it. Without a marked line in range everything is in the first part.
pub fn gutter_parts(lines: usize, error_line: Option<usize>) -> (String, Option<String>, String) {
    let marked = error_line.filter(|line| *line >= 1 && *line <= lines);
    let Some(marked) = marked else {
        let all = (1..=lines).map(|number| number.to_string()).collect::<Vec<_>>().join("\n");
        return (all, None, String::new());
    };
    let before_numbers: Vec<String> = (1..marked).map(|number| number.to_string()).collect();
    let mut before = before_numbers.join("\n");
    if marked > 1 {
        before.push('\n');
    }
    let mut after = String::new();
    if marked < lines {
        let rest = ((marked + 1)..=lines).map(|number| number.to_string()).collect::<Vec<_>>().join("\n");
        after = format!("\n{rest}");
    }
    (before, Some(marked.to_string()), after)
}

/// The byte offset of a 1-based line and column in `text`, clamped to the text.
pub fn byte_offset_for_line_column(text: &str, line: usize, column: usize) -> usize {
    let target = line.max(1);
    let wanted = column.max(1) - 1;
    let mut line_start = 0usize;
    for (index, part) in text.split_inclusive('\n').enumerate() {
        if index + 1 == target {
            let mut content_end = part.len();
            for (seen, (pos, ch)) in part.char_indices().enumerate() {
                if ch == '\n' {
                    content_end = pos;
                    break;
                }
                if seen == wanted {
                    return line_start + pos;
                }
            }
            return line_start + content_end.min(part.len());
        }
        line_start += part.len();
    }
    text.len()
}

/// The selection offset (UTF-16 code units, as the browser counts) of a 1-based line and column.
pub fn selection_offset(text: &str, line: usize, column: usize) -> usize {
    text[..byte_offset_for_line_column(text, line, column)].encode_utf16().count()
}

/// The byte offset for a browser selection offset (UTF-16 code units), clamped to the text.
pub fn byte_offset_for_utf16(text: &str, offset: usize) -> usize {
    let mut units = 0usize;
    for (pos, ch) in text.char_indices() {
        if units >= offset {
            return pos;
        }
        units += ch.len_utf16();
    }
    text.len()
}

/// The text with the selection replaced by two spaces, plus the selection offset after them.
fn insert_indent(text: &str, start: usize, end: usize) -> (String, usize) {
    let (begin, finish) = (byte_offset_for_utf16(text, start), byte_offset_for_utf16(text, end.max(start)));
    let mut next = String::with_capacity(text.len() + 2);
    next.push_str(&text[..begin]);
    next.push_str("  ");
    next.push_str(&text[finish..]);
    (next, start + 2)
}

#[derive(Properties, Clone, PartialEq, Debug)]
pub struct TextEditorProps {
    #[prop_or_default]
    pub value: String,
    #[prop_or_default]
    pub readonly: bool,
    /// Extra class on the outer element, for a page that sizes the editor itself.
    #[prop_or_default]
    pub class: Option<String>,
    /// Show the line-number gutter. Pages with short text pass false.
    #[prop_or(true)]
    pub show_gutter: bool,
    /// A disabled editor takes no input and looks disabled.
    #[prop_or_default]
    pub disabled: bool,
    /// Insert two spaces for Tab. Dialogs pass false so Tab moves the focus.
    #[prop_or(true)]
    pub tab_indent: bool,
    /// Colour bare filter lines instead of YAML and mapper lines.
    #[prop_or_default]
    pub filter_highlight: bool,
    /// Break long lines instead of scrolling sideways. For short text without a gutter only: all of it is coloured.
    #[prop_or_default]
    pub wrap_lines: bool,
    /// The 1-based error line to mark in the gutter, if any.
    #[prop_or_default]
    pub error_line: Option<usize>,
    /// A cursor move requested by the page, applied once per `seq`.
    #[prop_or_default]
    pub cursor_target: Option<CursorTarget>,
    pub on_change: Callback<String>,
}

/// The line height of the textarea in pixels, for scrolling a cursor target into view.
#[allow(clippy::cast_possible_truncation)]
fn line_height_px(textarea: &HtmlTextAreaElement) -> i32 {
    let window = match web_sys::window() {
        Some(window) => window,
        None => return 0,
    };
    let style = match window.get_computed_style(textarea) {
        Ok(Some(style)) => style,
        _ => return 0,
    };
    let parsed = style
        .get_property_value("line-height")
        .ok()
        .and_then(|value| value.trim_end_matches("px").parse::<f64>().ok())
        .unwrap_or(0.0);
    parsed as i32
}

fn focus_line(textarea: &HtmlTextAreaElement, text: &str, target: CursorTarget) {
    let offset = selection_offset(text, target.line, target.column);
    let offset = u32::try_from(offset).unwrap_or(u32::MAX);
    let _ = textarea.set_selection_range(offset, offset);
    let height = line_height_px(textarea);
    if height > 0 {
        let line = i32::try_from(target.line.saturating_sub(1)).unwrap_or(i32::MAX);
        let top = line.saturating_mul(height);
        textarea.set_scroll_top((top - height).max(0));
    }
}

/// The first line of the coloured window for the line at the top of the view.
const fn window_start(top_line: usize) -> usize { (top_line / WINDOW_STEP).saturating_sub(1) * WINDOW_STEP }

/// The number of lines in the coloured window for a view with `visible` lines.
fn window_lines(visible: usize) -> usize {
    ((visible.div_ceil(WINDOW_STEP) + WINDOW_SPARE_STEPS) * WINDOW_STEP).max(WINDOW_LINES)
}

/// The coloured window: its lines and the height of the text above it.
#[derive(Debug, Clone, Copy, PartialEq)]
struct ColorWindow {
    first: usize,
    lines: usize,
    offset: f64,
}

impl Default for ColorWindow {
    fn default() -> Self { Self { first: 0, lines: WINDOW_LINES, offset: 0.0 } }
}

/// Moves the coloured text along with the textarea and returns the window to render.
fn sync_colors(textarea: &HtmlTextAreaElement, colors: &NodeRef, lines: usize, wrap_lines: bool) -> ColorWindow {
    if let Some(colors) = colors.cast::<web_sys::HtmlElement>() {
        if wrap_lines {
            // Lines only break at the same places when a scrollbar takes its width from both.
            let _ = colors.style().set_property("width", &format!("{}px", textarea.client_width()));
        }
        let shift = format!("translate({}px, {}px)", -textarea.scroll_left(), -textarea.scroll_top());
        let _ = colors.style().set_property("transform", &shift);
    }
    if wrap_lines {
        return ColorWindow { first: 0, lines: usize::MAX, offset: 0.0 };
    }
    let padding = web_sys::window()
        .and_then(|window| window.get_computed_style(textarea).ok().flatten())
        .and_then(|style| style.get_property_value("padding-top").ok())
        .and_then(|value| value.trim_end_matches("px").parse::<f64>().ok())
        .unwrap_or_default();
    let line_height = (f64::from(textarea.scroll_height()) - 2.0 * padding) / lines.max(1) as f64;
    if line_height <= 0.0 {
        return ColorWindow::default();
    }
    let first = window_start((f64::from(textarea.scroll_top().max(0)) / line_height) as usize);
    let visible = (f64::from(textarea.client_height()) / line_height) as usize;
    ColorWindow { first, lines: window_lines(visible), offset: first as f64 * line_height }
}

fn colored_line(line: &str, filter_highlight: bool) -> Html {
    let found = if filter_highlight { filter_tokens(line) } else { tokens(line) };
    let spans = found.into_iter().map(|(kind, at)| {
        let text = line[at].to_string();
        if kind == TokenKind::Plain {
            html! { { text } }
        } else {
            html! { <span class={kind.class()}>{ text }</span> }
        }
    });
    html! { <>{ for spans }{ "\n" }</> }
}

/// A textarea with coloured text behind it and a gutter of line numbers. Tab inserts two spaces; Escape followed by
/// Tab leaves the field, so the keyboard is not trapped in the editor. The gutter scrolls with
/// the text and marks the error line, when the page passes one.
#[component]
pub fn TextEditor(props: &TextEditorProps) -> Html {
    let textarea_ref = use_node_ref();
    let gutter_ref = use_node_ref();
    let colors_ref = use_node_ref();
    let window = use_state_eq(ColorWindow::default);
    let escape_armed = use_mut_ref(|| false);
    let applied_cursor = use_mut_ref(|| 0_u32);

    // Keep the DOM value in step when the page replaces the text (file switch, reload).
    {
        let textarea_ref = textarea_ref.clone();
        let value = props.value.clone();
        use_effect_with(value, move |val| {
            if let Some(textarea) = textarea_ref.cast::<HtmlTextAreaElement>() {
                if textarea.value() != *val {
                    textarea.set_value(val);
                }
            }
            || ()
        });
    }

    // Move the cursor when the page asks for a new target.
    {
        let textarea_ref = textarea_ref.clone();
        let applied = applied_cursor.clone();
        let value = props.value.clone();
        use_effect_with(props.cursor_target, move |target| {
            if let Some(target) = target {
                if *applied.borrow() != target.seq {
                    *applied.borrow_mut() = target.seq;
                    if let Some(textarea) = textarea_ref.cast::<HtmlTextAreaElement>() {
                        textarea.focus().ok();
                        focus_line(&textarea, &value, *target);
                    }
                }
            }
            || ()
        });
    }

    let handle_input = {
        let on_change = props.on_change.clone();
        let blocked = props.readonly || props.disabled;
        let escape_armed = escape_armed.clone();
        Callback::from(move |event: InputEvent| {
            *escape_armed.borrow_mut() = false;
            if blocked {
                return;
            }
            if let Some(textarea) = event.target_dyn_into::<HtmlTextAreaElement>() {
                on_change.emit(textarea.value());
            }
        })
    };

    let handle_keydown = {
        let on_change = props.on_change.clone();
        let blocked = props.readonly || props.disabled;
        let tab_indent = props.tab_indent;
        let escape_armed = escape_armed.clone();
        Callback::from(move |event: KeyboardEvent| {
            if event.key() == "Escape" {
                *escape_armed.borrow_mut() = true;
                return;
            }
            if event.key() != "Tab" || event.shift_key() {
                *escape_armed.borrow_mut() = false;
                return;
            }
            if !tab_indent || blocked || *escape_armed.borrow() {
                // Without indent, in readonly text and after Escape, Tab keeps the default focus move.
                *escape_armed.borrow_mut() = false;
                return;
            }
            *escape_armed.borrow_mut() = false;
            let Some(textarea) = event.target_dyn_into::<HtmlTextAreaElement>() else { return };
            let (Ok(Some(start)), Ok(Some(end))) = (textarea.selection_start(), textarea.selection_end()) else {
                return;
            };
            let (Ok(start), Ok(end)) = (usize::try_from(start), usize::try_from(end)) else { return };
            event.prevent_default();
            let (next, caret) = insert_indent(&textarea.value(), start, end);
            textarea.set_value(&next);
            let caret = u32::try_from(caret).unwrap_or(u32::MAX);
            let _ = textarea.set_selection_range(caret, caret);
            on_change.emit(next);
        })
    };

    let lines = line_count(&props.value);
    let wrap_lines = props.wrap_lines;
    {
        let textarea_ref = textarea_ref.clone();
        let colors_ref = colors_ref.clone();
        let window = window.clone();
        use_effect_with(props.value.clone(), move |_| {
            if let Some(textarea) = textarea_ref.cast::<HtmlTextAreaElement>() {
                window.set(sync_colors(&textarea, &colors_ref, lines, wrap_lines));
            }
            || ()
        });
    }

    // A new size can bring another font size and with it other line heights.
    {
        let textarea_ref = textarea_ref.clone();
        let colors_ref = colors_ref.clone();
        let window = window.clone();
        use_effect_with(lines, move |&lines| {
            let textarea = textarea_ref.cast::<HtmlTextAreaElement>();
            let update = {
                let textarea = textarea.clone();
                move || {
                    if let Some(textarea) = &textarea {
                        window.set(sync_colors(textarea, &colors_ref, lines, wrap_lines));
                    }
                }
            };
            let callback = Closure::<dyn FnMut(js_sys::Array, ResizeObserver)>::new(move |_, _| update());
            let observer = ResizeObserver::new(callback.as_ref().unchecked_ref()).ok();
            if let (Some(observer), Some(textarea)) = (&observer, &textarea) {
                observer.observe(textarea);
            }
            move || {
                if let Some(observer) = observer {
                    observer.disconnect();
                }
                drop(callback);
            }
        });
    }

    let handle_scroll = {
        let textarea_ref = textarea_ref.clone();
        let colors_ref = colors_ref.clone();
        let window = window.clone();
        let gutter_ref = gutter_ref.clone();
        Callback::from(move |_: web_sys::Event| {
            if let Some(textarea) = textarea_ref.cast::<HtmlTextAreaElement>() {
                if let Some(gutter) = gutter_ref.cast::<web_sys::HtmlElement>() {
                    gutter.set_scroll_top(textarea.scroll_top());
                }
                window.set(sync_colors(&textarea, &colors_ref, lines, wrap_lines));
            }
        })
    };

    let handle_blur = {
        let escape_armed = escape_armed.clone();
        Callback::from(move |_: web_sys::FocusEvent| *escape_armed.borrow_mut() = false)
    };

    let (gutter_before, gutter_marked, gutter_after) = gutter_parts(lines, props.error_line);
    let gutter = match gutter_marked {
        Some(marked) => html! {
            <pre class="tp__mappings-editor__numbers">{ gutter_before }<span class="tp__mappings-editor__number--error">{ marked }</span>{ gutter_after }</pre>
        },
        None => html! { <pre class="tp__mappings-editor__numbers">{ gutter_before }</pre> },
    };
    let gutter_html = if props.show_gutter {
        html! {
            <div class="tp__mappings-editor__gutter" ref={gutter_ref} aria-hidden="true">
                { gutter }
            </div>
        }
    } else {
        html! {}
    };
    let filter_highlight = props.filter_highlight;
    let colored_lines = use_memo(
        (props.value.clone(), window.first, window.lines, filter_highlight),
        |(value, first, limit, filter_highlight)| {
            value
                .split('\n')
                .skip(*first)
                .take(*limit)
                .map(|line| colored_line(line, *filter_highlight))
                .collect::<Vec<Html>>()
        },
    );
    html! {
        <div class={classes!("tp__mappings-editor", props.class.clone(), props.disabled.then_some("tp__mappings-editor--disabled"),
            wrap_lines.then_some("tp__mappings-editor--wrap"))} dir="ltr">
            { gutter_html }
            <div class="tp__mappings-editor__code">
            <pre class="tp__mappings-editor__colors" ref={colors_ref} dir="ltr" aria-hidden="true">
                <div style={format!("height:{}px", window.offset)}></div>
                { for colored_lines.iter().cloned() }
            </pre>
            <textarea
                class="tp__mappings-editor__textarea"
                ref={textarea_ref}
                value={props.value.clone()}
                readonly={props.readonly}
                disabled={props.disabled}
                dir="ltr"
                wrap={if wrap_lines { "soft" } else { "off" }}
                spellcheck={false.to_string()}
                autocapitalize="off"
                oninput={handle_input}
                onkeydown={handle_keydown}
                onscroll={handle_scroll}
                onblur={handle_blur}
            />
            </div>
        </div>
    }
}

#[cfg(test)]
mod tests {
    use super::{
        byte_offset_for_line_column, byte_offset_for_utf16, gutter_parts, insert_indent, line_count, selection_offset,
        window_lines, window_start, WINDOW_LINES, WINDOW_STEP,
    };

    #[test]
    fn the_coloured_window_starts_one_step_above_the_view() {
        assert_eq!(window_start(0), 0);
        assert_eq!(window_start(WINDOW_STEP * 2 - 1), 0);
        assert_eq!(window_start(WINDOW_STEP * 2), WINDOW_STEP);
        assert_eq!(window_start(1_000), 960);
    }

    #[test]
    fn the_coloured_window_reaches_the_end_of_a_tall_view() {
        assert_eq!(window_lines(0), WINDOW_LINES);
        for visible in [40, 161, 300, 1_000] {
            for top in [0, 79, 80, 999] {
                assert!(window_start(top) + window_lines(visible) > top + visible, "{visible} {top}");
            }
        }
    }

    #[test]
    fn line_count_counts_newlines_plus_one() {
        assert_eq!(line_count(""), 1);
        assert_eq!(line_count("a"), 1);
        assert_eq!(line_count("a\nb"), 2);
        assert_eq!(line_count("a\n"), 2);
        assert_eq!(line_count("a\nb\nc"), 3);
    }

    #[test]
    fn line_column_offsets_land_on_the_named_character() {
        let text = "ab\ncde\nf";
        assert_eq!(byte_offset_for_line_column(text, 1, 1), 0);
        assert_eq!(byte_offset_for_line_column(text, 1, 3), 2);
        assert_eq!(byte_offset_for_line_column(text, 2, 1), 3);
        assert_eq!(byte_offset_for_line_column(text, 2, 3), 5);
        assert_eq!(byte_offset_for_line_column(text, 3, 2), 8);
    }

    #[test]
    fn line_column_offsets_clamp_to_the_text() {
        let text = "ab\ncd";
        assert_eq!(byte_offset_for_line_column(text, 1, 99), 2);
        assert_eq!(byte_offset_for_line_column(text, 9, 1), 5);
        assert_eq!(byte_offset_for_line_column(text, 0, 0), 0);
        assert_eq!(byte_offset_for_line_column("", 4, 7), 0);
    }

    #[test]
    fn selection_offset_counts_utf16_units() {
        // The emoji is two UTF-16 code units, so line 2 starts at offset 3.
        let text = "\u{1F600}\nx";
        assert_eq!(selection_offset(text, 1, 2), 2);
        assert_eq!(selection_offset(text, 2, 1), 3);
        assert_eq!(selection_offset(text, 2, 2), 4);
    }

    #[test]
    fn utf16_offset_maps_back_to_byte_offsets() {
        let text = "a\u{1F600}b";
        assert_eq!(byte_offset_for_utf16(text, 0), 0);
        assert_eq!(byte_offset_for_utf16(text, 1), 1);
        assert_eq!(byte_offset_for_utf16(text, 3), 5);
        assert_eq!(byte_offset_for_utf16(text, 4), 6);
        assert_eq!(byte_offset_for_utf16(text, 99), 6);
    }

    #[test]
    fn gutter_parts_split_the_numbers_around_the_marked_line() {
        assert_eq!(gutter_parts(3, None), ("1\n2\n3".to_string(), None, String::new()));
        assert_eq!(gutter_parts(3, Some(2)), ("1\n".to_string(), Some("2".to_string()), "\n3".to_string()));
        assert_eq!(gutter_parts(3, Some(1)), (String::new(), Some("1".to_string()), "\n2\n3".to_string()));
        assert_eq!(gutter_parts(3, Some(3)), ("1\n2\n".to_string(), Some("3".to_string()), String::new()));
        assert_eq!(gutter_parts(1, Some(1)), (String::new(), Some("1".to_string()), String::new()));
        assert_eq!(gutter_parts(3, Some(9)), ("1\n2\n3".to_string(), None, String::new()));
        assert_eq!(gutter_parts(3, Some(0)), ("1\n2\n3".to_string(), None, String::new()));
    }

    #[test]
    fn indent_replaces_the_selection_and_keeps_the_caret_after_it() {
        assert_eq!(insert_indent("ab\ncd", 1, 1), ("a  b\ncd".to_string(), 3));
        assert_eq!(insert_indent("abcd", 1, 3), ("a  d".to_string(), 3));
        assert_eq!(insert_indent("", 0, 0), ("  ".to_string(), 2));
        assert_eq!(insert_indent("ab", 2, 2), ("ab  ".to_string(), 4));
    }
}
