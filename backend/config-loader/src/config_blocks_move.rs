//! Moves the flat custom stream response and interner GC keys of `config.yml` into their blocks, once at the start.
//!
//! The file is changed as text where possible, so comments and env references stay.

use crate::source_patch::{
    apply_scalar_edits, comment_starts_in, detect_newline, flow_mapping_start_at, line_end_offset, span_byte_range,
    TextEdit,
};
use log::{info, warn};
use serde_saphyr::Spanned;
use shared::{error::TuliproxError, model::ConfigDto};
use std::{ops::Range, path::Path};
use tuliprox_core::{model::Config, utils::EnvResolvingReader};

/// The old flat keys with the place they moved to, in warning order.
const OLD_KEYS: [(&str, &str); 6] = [
    ("custom_stream_response_enabled", "custom_stream_response.enabled"),
    ("custom_stream_response_path", "custom_stream_response.path"),
    ("custom_stream_response_timeout_secs", "custom_stream_response.timeout_secs"),
    ("custom_stream_response_error_status", "custom_stream_response.error_status"),
    ("interner_gc_interval_secs", "interner_gc.interval_secs"),
    ("interner_gc_min_pool_size", "interner_gc.min_pool_size"),
];

/// A key without a value or with `null` is in the file too, a plain `Option` would hide it.
fn present<'de, D: serde::Deserializer<'de>>(deserializer: D) -> Result<Option<Spanned<serde_json::Value>>, D::Error> {
    serde::Deserialize::deserialize(deserializer).map(Some)
}

const MOVED_INDENT: &str = "  ";

#[derive(serde::Deserialize)]
struct Document {
    #[serde(default, deserialize_with = "present")]
    custom_stream_response_enabled: Option<Spanned<serde_json::Value>>,
    #[serde(default, deserialize_with = "present")]
    custom_stream_response_path: Option<Spanned<serde_json::Value>>,
    #[serde(default, deserialize_with = "present")]
    custom_stream_response_timeout_secs: Option<Spanned<serde_json::Value>>,
    #[serde(default, deserialize_with = "present")]
    custom_stream_response_error_status: Option<Spanned<serde_json::Value>>,
    #[serde(default, deserialize_with = "present")]
    interner_gc_interval_secs: Option<Spanned<serde_json::Value>>,
    #[serde(default, deserialize_with = "present")]
    interner_gc_min_pool_size: Option<Spanned<serde_json::Value>>,
    #[serde(default)]
    custom_stream_response: Option<CustomBlock>,
    #[serde(default)]
    interner_gc: Option<InternerBlock>,
}

#[derive(serde::Deserialize)]
struct CustomBlock {
    #[serde(default, deserialize_with = "present")]
    enabled: Option<Spanned<serde_json::Value>>,
    #[serde(default, deserialize_with = "present")]
    path: Option<Spanned<serde_json::Value>>,
    #[serde(default, deserialize_with = "present")]
    timeout_secs: Option<Spanned<serde_json::Value>>,
    #[serde(default, deserialize_with = "present")]
    error_status: Option<Spanned<serde_json::Value>>,
}

#[derive(serde::Deserialize)]
struct InternerBlock {
    #[serde(default, deserialize_with = "present")]
    interval_secs: Option<Spanned<serde_json::Value>>,
    #[serde(default, deserialize_with = "present")]
    min_pool_size: Option<Spanned<serde_json::Value>>,
}

fn refused(reason: &str) -> TuliproxError { TuliproxError::Config(format!("config.yml: {reason}")) }

struct Line {
    start: usize,
    end: usize,
    content_end: usize,
}

fn lines(text: &str) -> Vec<Line> {
    let mut result = Vec::new();
    let mut start = 0;
    for chunk in text.split_inclusive('\n') {
        let end = start + chunk.len();
        let mut content_end = end;
        if text[start..end].ends_with('\n') {
            content_end -= 1;
            if text[start..content_end].ends_with('\r') {
                content_end -= 1;
            }
        }
        result.push(Line { start, end, content_end });
        start = end;
    }
    result
}

fn content<'a>(text: &'a str, line: &Line) -> &'a str { &text[line.start..line.content_end] }

/// An indented comment belongs to the block above it, not to the top-level key below.
fn is_top_level_comment(text: &str, line: &Line) -> bool { content(text, line).starts_with('#') }

/// Line indexes of a top-level `key:` line.
fn key_lines(text: &str, lines: &[Line], key: &str) -> Vec<usize> {
    lines
        .iter()
        .enumerate()
        .filter(|(_, line)| {
            let text_line = content(text, line);
            text_line.len() > key.len()
                && text_line.starts_with(key)
                && text_line.as_bytes().get(key.len()) == Some(&b':')
        })
        .map(|(index, _)| index)
        .collect()
}

/// The first comment start in the line, quote aware.
fn comment_start(text: &str, line: &Line) -> Option<usize> {
    let line_text = content(text, line);
    line_text
        .match_indices('#')
        .map(|(index, _)| line.start + index)
        .find(|position| comment_starts_in(text, &(line.start..position + 1)))
}

/// The value text behind the first colon of the line, without its comment.
fn header_value<'a>(text: &'a str, line: &Line) -> &'a str {
    let line_text = content(text, line);
    let after_colon = line_text.split_once(':').map_or("", |(_, value)| value);
    let absolute = line.start + (line_text.len() - after_colon.len());
    let end = comment_start(text, line).unwrap_or(line.content_end);
    text[absolute..end].trim()
}

fn refused_anchor() -> TuliproxError { refused("an old key uses an anchor or alias and is not moved") }

fn value_range(spanned: &Spanned<serde_json::Value>) -> Result<Range<usize>, TuliproxError> {
    span_byte_range(spanned).map_err(|_| refused_anchor())
}

/// One old flat key in the file, with the comment lines above it.
struct Entry {
    new_field: &'static str,
    range: Range<usize>,
    /// The part of `range` without the comment lines above the key.
    key_range: Range<usize>,
    /// Any trailing inline comment on the key line, kept if the key itself is dropped.
    dropped_comment: Option<String>,
    moved: String,
}

fn entry(
    text: &str,
    lines: &[Line],
    old_key: &str,
    new_field: &'static str,
    spanned: &Spanned<serde_json::Value>,
) -> Result<Entry, TuliproxError> {
    let candidates = key_lines(text, lines, old_key);
    if candidates.len() != 1 {
        return Err(refused("the layout of an old key is not supported"));
    }
    let range = value_range(spanned)?;
    if flow_mapping_start_at(text, &range).is_some() {
        return Err(refused("an old key is in a flow mapping and is not moved"));
    }
    let key_index = candidates[0];
    let key_line = &lines[key_index];
    let value = header_value(text, key_line);
    if value.starts_with('&') || value.starts_with('*') {
        return Err(refused_anchor());
    }
    // The place of a missing value can be behind the line of its key.
    let end = if spanned.value.is_null() { key_line.end } else { line_end_offset(text, range.end.max(key_line.start)) };
    let mut first_index = key_index;
    while first_index > 0 && is_top_level_comment(text, &lines[first_index - 1]) {
        first_index -= 1;
    }
    let entry_range = lines[first_index].start..end;
    let segment = &text[entry_range.clone()];
    let key_offset = key_index - first_index;
    let mut moved = String::new();
    for (index, line) in segment.split_inclusive('\n').enumerate() {
        if index == key_offset {
            let colon = line.find(':').ok_or_else(|| refused("the layout of an old key is not supported"))?;
            moved.push_str(MOVED_INDENT);
            moved.push_str(new_field);
            moved.push_str(&line[colon..]);
        } else {
            moved.push_str(MOVED_INDENT);
            moved.push_str(line);
        }
    }
    let dropped_comment = comment_start(text, key_line)
        .map(|pos| format!("{}{}", &text[pos..key_line.content_end], &text[key_line.content_end..key_line.end]));
    Ok(Entry { new_field, range: entry_range, key_range: key_line.start..end, dropped_comment, moved })
}

fn present_fields<const N: usize>(fields: [(&'static str, bool); N]) -> Vec<&'static str> {
    fields.into_iter().filter(|(_, is_present)| *is_present).map(|(name, _)| name).collect()
}

fn ensure_newline(text: &mut String, newline: &str) {
    if !text.is_empty() && !text.ends_with('\n') {
        text.push_str(newline);
    }
}

/// The edits of one group: a new block where the first old key stood, or the
/// missing fields added to the block that is already there.
fn group_edits(
    text: &str,
    lines: &[Line],
    block_name: &str,
    mut entries: Vec<Entry>,
    present: &[&str],
) -> Result<Vec<TextEdit>, TuliproxError> {
    if entries.is_empty() {
        return Ok(Vec::new());
    }
    entries.sort_by_key(|entry| entry.range.start);
    let newline = detect_newline(text);
    let headers = key_lines(text, lines, block_name);
    if headers.is_empty() {
        let mut block_text = format!("{block_name}:{newline}");
        for entry in &entries {
            block_text.push_str(&entry.moved);
            ensure_newline(&mut block_text, newline);
        }
        let mut edits = Vec::new();
        for (index, entry) in entries.into_iter().enumerate() {
            if index == 0 {
                edits.push(TextEdit { range: entry.range, replacement: block_text.clone() });
            } else {
                edits.push(TextEdit { range: entry.range, replacement: String::new() });
            }
        }
        return Ok(edits);
    }
    let [header_index] = headers[..] else {
        return Err(refused("the layout of a block is not supported"));
    };
    let header = &lines[header_index];
    if !header_value(text, header).is_empty() {
        return Err(refused("a block is not written as a list of fields and is not changed"));
    }
    let indent = lines[header_index + 1..]
        .iter()
        .map(|line| content(text, line))
        .find(|line| !line.trim().is_empty() && !line.trim_start().starts_with('#'))
        .map(|line| &line[..line.len() - line.trim_start_matches(' ').len()])
        .filter(|indent| !indent.is_empty())
        .unwrap_or(MOVED_INDENT);
    let mut edits = Vec::new();
    let mut added = String::new();
    for entry in entries {
        if present.contains(&entry.new_field) {
            // The comment above the key stays, it can hold a note of the user.
            edits.push(TextEdit { range: entry.key_range, replacement: entry.dropped_comment.unwrap_or_default() });
            continue;
        }
        for line in entry.moved.split_inclusive('\n') {
            added.push_str(indent);
            added.push_str(line.strip_prefix(MOVED_INDENT).unwrap_or(line));
        }
        ensure_newline(&mut added, newline);
        edits.push(TextEdit { range: entry.range, replacement: String::new() });
    }
    if !added.is_empty() {
        if header.end == header.content_end {
            added.insert_str(0, newline);
        }
        edits.push(TextEdit { range: header.end..header.end, replacement: added });
    }
    Ok(edits)
}

fn parse_config(text: &str) -> Result<ConfigDto, TuliproxError> {
    let reader = EnvResolvingReader::new(std::io::BufReader::new(text.as_bytes()));
    // The parser quotes the text around an error, with the env values filled in.
    shared::utils::yaml_from_reader(reader)
        .map_err(|err| refused(&format!("can not be read: {}", crate::yaml_error_without_content(&err))))
}

fn is_top_level_flow(text: &str, lines: &[Line]) -> bool {
    lines
        .iter()
        .map(|line| content(text, line))
        .find(|line| {
            let trimmed = line.trim();
            !trimmed.is_empty() && !trimmed.starts_with('#') && trimmed != "---"
        })
        .is_some_and(|line| line.trim_start().starts_with('{'))
}

/// The old keys that are still in the text, best effort for the warning.
fn present_old_keys(text: &str) -> Vec<(&'static str, &'static str)> {
    if let Ok(document) = shared::utils::yaml_from_str::<Document>(text) {
        let present = [
            (document.custom_stream_response_enabled.is_some(), OLD_KEYS[0]),
            (document.custom_stream_response_path.is_some(), OLD_KEYS[1]),
            (document.custom_stream_response_timeout_secs.is_some(), OLD_KEYS[2]),
            (document.custom_stream_response_error_status.is_some(), OLD_KEYS[3]),
            (document.interner_gc_interval_secs.is_some(), OLD_KEYS[4]),
            (document.interner_gc_min_pool_size.is_some(), OLD_KEYS[5]),
        ];
        return present.into_iter().filter(|(found, _)| *found).map(|(_, pair)| pair).collect();
    }
    let file_lines = lines(text);
    OLD_KEYS.iter().copied().filter(|(old, _)| !key_lines(text, &file_lines, old).is_empty()).collect()
}

fn warn_still_present(config_file: &str, text: &str, reason: &str) {
    let keys = present_old_keys(text);
    if keys.is_empty() {
        return;
    }
    let names: Vec<String> = keys.iter().map(|(old, new)| format!("{old} (now {new})")).collect();
    warn!(
        "The deprecated flat keys in {config_file} keep working and were not moved into their blocks \
         ({reason}): {}",
        names.join(", ")
    );
}

/// The file with the blocks, `None` when there is nothing to move.
fn moved_text(text: &str) -> Result<Option<String>, TuliproxError> {
    let document: Document = shared::utils::yaml_from_str(text).map_err(|_| refused("layout is not supported"))?;
    let has_old = document.custom_stream_response_enabled.is_some()
        || document.custom_stream_response_path.is_some()
        || document.custom_stream_response_timeout_secs.is_some()
        || document.custom_stream_response_error_status.is_some()
        || document.interner_gc_interval_secs.is_some()
        || document.interner_gc_min_pool_size.is_some();
    if !has_old {
        return Ok(None);
    }
    let file_lines = lines(text);
    if is_top_level_flow(text, &file_lines) {
        return Err(refused("the config is a flow mapping and is not changed"));
    }
    let before = parse_config(text)?;
    let mut custom_entries = Vec::new();
    if let Some(spanned) = &document.custom_stream_response_enabled {
        custom_entries.push(entry(text, &file_lines, "custom_stream_response_enabled", "enabled", spanned)?);
    }
    if let Some(spanned) = &document.custom_stream_response_path {
        custom_entries.push(entry(text, &file_lines, "custom_stream_response_path", "path", spanned)?);
    }
    if let Some(spanned) = &document.custom_stream_response_timeout_secs {
        custom_entries.push(entry(text, &file_lines, "custom_stream_response_timeout_secs", "timeout_secs", spanned)?);
    }
    if let Some(spanned) = &document.custom_stream_response_error_status {
        custom_entries.push(entry(text, &file_lines, "custom_stream_response_error_status", "error_status", spanned)?);
    }
    let custom_present = document
        .custom_stream_response
        .as_ref()
        .map(|block| {
            present_fields([
                ("enabled", block.enabled.is_some()),
                ("path", block.path.is_some()),
                ("timeout_secs", block.timeout_secs.is_some()),
                ("error_status", block.error_status.is_some()),
            ])
        })
        .unwrap_or_default();
    let mut interner_entries = Vec::new();
    if let Some(spanned) = &document.interner_gc_interval_secs {
        interner_entries.push(entry(text, &file_lines, "interner_gc_interval_secs", "interval_secs", spanned)?);
    }
    if let Some(spanned) = &document.interner_gc_min_pool_size {
        interner_entries.push(entry(text, &file_lines, "interner_gc_min_pool_size", "min_pool_size", spanned)?);
    }
    let interner_present = document
        .interner_gc
        .as_ref()
        .map(|block| {
            present_fields([
                ("interval_secs", block.interval_secs.is_some()),
                ("min_pool_size", block.min_pool_size.is_some()),
            ])
        })
        .unwrap_or_default();
    let mut edits = group_edits(text, &file_lines, "custom_stream_response", custom_entries, &custom_present)?;
    edits.extend(group_edits(text, &file_lines, "interner_gc", interner_entries, &interner_present)?);
    let edited = apply_scalar_edits(text, edits)?;
    let after = parse_config(&edited)?;
    if after != before {
        return Err(refused("the moved keys would not give the same config"));
    }
    Ok(Some(edited))
}

/// Moves the flat keys in the file. A failure leaves the file as it is, the old form keeps working.
/// Returns whether the file was changed.
pub async fn move_config_blocks_in_file(config: &ConfigDto, home_path: &str, config_file: &str) -> bool {
    let Ok(content) = tokio::fs::read(config_file).await else { return false };
    let revision = blake3::hash(&content);
    let Ok(text) = String::from_utf8(content) else { return false };
    let moved = match moved_text(&text) {
        Ok(Some(moved)) => moved,
        Ok(None) => return false,
        Err(err) => {
            warn_still_present(config_file, &text, &err.to_string());
            return false;
        }
    };
    if !config.auto_write_config_files {
        warn_still_present(config_file, &text, "auto_write_config_files is off");
        return false;
    }
    if !crate::file_is_writable(Path::new(config_file)).await {
        warn_still_present(config_file, &text, "the file is read-only");
        return false;
    }
    let mut runtime = Config::from(config);
    runtime.prepare_directories(home_path);
    let backup_dir = runtime.get_backup_dir().into_owned();
    match crate::write_config_text_file(config_file, &backup_dir, &moved, "config.yml", Some(revision)).await {
        Ok(true) => {
            info!(
                "Moved the flat keys in {config_file} into the custom_stream_response and interner_gc blocks, \
                 the old file is in {backup_dir}"
            );
            true
        }
        Ok(false) => false,
        Err(err) => {
            warn_still_present(config_file, &text, &format!("the file could not be written: {err}"));
            false
        }
    }
}

/// Moves the flat keys of `config_file` when automatic writes are on.
pub async fn move_config_blocks_at_start(config_file: &str, home_path: &str) {
    if !Path::new(config_file).is_file() {
        return;
    }
    // A broken config is reported by the start that follows.
    if let Ok(config) = crate::read_config_file(config_file, true, false) {
        move_config_blocks_in_file(&config, home_path, config_file).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const API: &str = "api:\n  host: 127.0.0.1\n  port: 8901\n  web_root: ./web\n";

    #[test]
    fn comments_env_and_apart_keys_move_with_their_values() {
        let text = format!(
            "# the resources\ncustom_stream_response_path: ${{env:TULIPROX_HOME}}/resources # behind the path\n{API}\
             # about the gc\ninterner_gc_interval_secs: 30 # behind the interval\n\ncustom_stream_response_enabled: false\n\
             interner_gc_min_pool_size: 9\n"
        );
        let expected = format!(
            "custom_stream_response:\n  # the resources\n  path: ${{env:TULIPROX_HOME}}/resources # behind the path\n  \
             enabled: false\n{API}interner_gc:\n  # about the gc\n  interval_secs: 30 # behind the interval\n  \
             min_pool_size: 9\n\n"
        );
        let moved = moved_text(&text).expect("moved").expect("something to move");
        assert_eq!(moved, expected);
        assert_eq!(parse_config(&moved).expect("parses"), parse_config(&text).expect("parses"));
        assert_eq!(moved_text(&moved).expect("second run"), None);
    }

    #[test]
    fn crlf_stays_crlf() {
        let text = format!("{API}custom_stream_response_timeout_secs: 5\r\ninterner_gc_interval_secs: 30\r\n");
        let expected =
            format!("{API}custom_stream_response:\r\n  timeout_secs: 5\r\ninterner_gc:\r\n  interval_secs: 30\r\n");
        assert_eq!(moved_text(&text).expect("moved").expect("something to move"), expected);
    }

    #[test]
    fn a_present_block_gains_the_missing_fields_and_loses_the_duplicate_keys() {
        let text = format!(
            "{API}custom_stream_response:\n  enabled: true\ncustom_stream_response_enabled: false\n\
             custom_stream_response_timeout_secs: 5\ninterner_gc_interval_secs: 30\n"
        );
        let expected = format!(
            "{API}custom_stream_response:\n  timeout_secs: 5\n  enabled: true\ninterner_gc:\n  interval_secs: 30\n"
        );
        let moved = moved_text(&text).expect("moved").expect("something to move");
        assert_eq!(moved, expected);
        assert_eq!(parse_config(&moved).expect("parses"), parse_config(&text).expect("parses"));
    }

    #[test]
    fn keys_without_a_value_move_too() {
        for value in ["null", "~", "", "# none"] {
            let text = format!(
                "custom_stream_response_path: {value}\n# about the api\n{API}custom_stream_response_timeout_secs: 5\n"
            );
            let expected =
                format!("custom_stream_response:\n  path: {value}\n  timeout_secs: 5\n# about the api\n{API}");
            let moved = moved_text(&text).expect("moved").expect("something to move");
            assert_eq!(moved, expected);
            assert_eq!(moved_text(&moved).expect("second run"), None);
        }
    }

    #[test]
    fn added_fields_take_the_indent_of_the_block() {
        let text = format!(
            "custom_stream_response:\n    enabled: false\n{API}# seconds\ncustom_stream_response_timeout_secs: 5\n"
        );
        let expected =
            format!("custom_stream_response:\n    # seconds\n    timeout_secs: 5\n    enabled: false\n{API}");
        assert_eq!(moved_text(&text).expect("moved").expect("something to move"), expected);
    }

    #[test]
    fn a_block_with_an_empty_path_or_without_fields_takes_the_old_keys() {
        for (block, moved_block) in [
            ("\n  path: null\n", "\n  enabled: false\n  path: null\n"),
            ("\n  path:\n    /srv/res\n", "\n  enabled: false\n  path:\n    /srv/res\n"),
            (" # later\n", " # later\n  enabled: false\n"),
        ] {
            let text = format!("custom_stream_response:{block}{API}custom_stream_response_enabled: false\n");
            let expected = format!("custom_stream_response:{moved_block}{API}");
            assert_eq!(moved_text(&text).expect("moved").expect("something to move"), expected);
        }
    }

    #[test]
    fn comments_of_other_blocks_and_of_dropped_keys_stay() {
        let text = format!(
            "custom_stream_response:\n  enabled: true\n{API}  # listen_backlog: 64\n\
             custom_stream_response_timeout_secs: 5\n# off behind nginx\ncustom_stream_response_enabled: false\n"
        );
        let expected = format!(
            "custom_stream_response:\n  timeout_secs: 5\n  enabled: true\n{API}  # listen_backlog: 64\n\
             # off behind nginx\n"
        );
        assert_eq!(moved_text(&text).expect("moved").expect("something to move"), expected);
    }

    #[test]
    fn an_error_does_not_quote_the_file() {
        let text = format!("{API}default_user_agent: top-secret\nconnect_timeout_secs: top-secret\n");
        let error = parse_config(&text).expect_err("wrong type").to_string();
        assert!(!error.contains("top-secret"), "{error}");
        assert!(error.contains("line 6"), "{error}");
    }

    #[test]
    fn a_last_line_without_a_newline_moves_up() {
        let text = format!("interner_gc_interval_secs: 30\n{API}interner_gc_min_pool_size: 9");
        let expected = format!("interner_gc:\n  interval_secs: 30\n  min_pool_size: 9\n{API}");
        assert_eq!(moved_text(&text).expect("moved").expect("something to move"), expected);
    }

    #[test]
    fn a_key_name_inside_a_multiline_string_is_not_touched() {
        let text = format!(
            "{API}default_user_agent: |\n  custom_stream_response_enabled: false\n  interner_gc_interval_secs: 999\n\
             custom_stream_response_enabled: false\n"
        );
        let expected = format!(
            "{API}default_user_agent: |\n  custom_stream_response_enabled: false\n  interner_gc_interval_secs: 999\n\
             custom_stream_response:\n  enabled: false\n"
        );
        assert_eq!(moved_text(&text).expect("moved").expect("something to move"), expected);
    }

    #[test]
    fn an_old_key_name_inside_another_block_is_not_touched() {
        let nested = concat!(
            "plugins:\n",
            "  plugins:\n",
            "    - id: demo-plugin\n",
            "      settings:\n",
            "        custom_stream_response_enabled: false\n",
            "        interner_gc_interval_secs: 999\n",
        );
        let text = format!("{API}{nested}custom_stream_response_enabled: false\ninterner_gc_min_pool_size: 9\n");
        let expected =
            format!("{API}{nested}custom_stream_response:\n  enabled: false\ninterner_gc:\n  min_pool_size: 9\n");
        let moved = moved_text(&text).expect("moved").expect("something to move");
        assert_eq!(moved, expected);
        assert_eq!(parse_config(&moved).expect("parses"), parse_config(&text).expect("parses"));
    }

    #[test]
    fn a_top_level_flow_mapping_is_refused() {
        let text = "{api: {host: 127.0.0.1, port: 8901, web_root: ./web}, custom_stream_response_enabled: false}\n";
        assert!(moved_text(text).is_err(), "flow mapping must be refused");
    }

    #[test]
    fn anchors_and_duplicate_keys_are_refused() {
        let anchored = format!("{API}custom_stream_response_path: &res /srv/res\n");
        assert!(moved_text(&anchored).is_err(), "anchor must be refused");
        let duplicated = format!("{API}custom_stream_response_enabled: false\ncustom_stream_response_enabled: true\n");
        assert!(moved_text(&duplicated).is_err(), "duplicate keys must be refused");
    }

    #[test]
    fn the_real_config_in_its_old_form_moves_to_the_same_config() {
        let real_path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../config/config.yml");
        let real = std::fs::read_to_string(&real_path).expect("real config");
        assert_eq!(moved_text(&real).expect("real config parses"), None, "the shipped config uses the blocks");
        let old_form = real
            .replace(
                "custom_stream_response:\n  path: ${env:TULIPROX_HOME}/resources\n",
                "custom_stream_response_path: ${env:TULIPROX_HOME}/resources\n",
            )
            .replace(
                "interner_gc:\n  interval_secs: 180\n  min_pool_size: 100\n",
                "interner_gc_interval_secs: 180\ninterner_gc_min_pool_size: 100\n",
            );
        assert!(old_form.contains("custom_stream_response_path: ${env:TULIPROX_HOME}/resources\n"), "old form built");
        assert!(old_form.contains("interner_gc_interval_secs: 180\n"), "old form built");
        let moved = moved_text(&old_form).expect("moved").expect("something to move");
        assert!(moved.contains("custom_stream_response:\n  path: ${env:TULIPROX_HOME}/resources\n"), "{moved}");
        assert!(moved.contains("interner_gc:\n  interval_secs: 180\n  min_pool_size: 100\n"), "{moved}");
        assert_eq!(parse_config(&moved).expect("parses"), parse_config(&old_form).expect("parses"));
    }

    #[tokio::test]
    async fn the_file_is_only_written_when_automatic_writes_are_on_and_a_copy_is_kept() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("config.yml");
        let home = dir.path().to_string_lossy().into_owned();
        let backup = dir.path().join("data").join("backup");
        let original = format!("{API}custom_stream_response_enabled: false\ninterner_gc_interval_secs: 30\n");
        std::fs::write(&path, &original).expect("write");
        let file = path.to_string_lossy().into_owned();
        let mut config =
            ConfigDto { storage_dir: Some("data".to_string()), auto_write_config_files: false, ..ConfigDto::default() };

        assert!(!move_config_blocks_in_file(&config, &home, &file).await);
        assert_eq!(std::fs::read_to_string(&path).expect("read"), original);
        assert!(!backup.exists());

        config.auto_write_config_files = true;
        assert!(move_config_blocks_in_file(&config, &home, &file).await);
        let moved = std::fs::read_to_string(&path).expect("read");
        assert!(moved.contains("custom_stream_response:\n  enabled: false\n"), "{moved}");
        assert!(moved.contains("interner_gc:\n  interval_secs: 30\n"), "{moved}");
        let copies: Vec<_> =
            std::fs::read_dir(&backup).expect("backup").map(|entry| entry.expect("entry").path()).collect();
        assert_eq!(copies.len(), 1);
        assert_eq!(std::fs::read_to_string(&copies[0]).expect("copy"), original);

        let bytes = std::fs::read(&path).expect("read");
        let modified = std::fs::metadata(&path).expect("metadata").modified().expect("modified");
        assert!(!move_config_blocks_in_file(&config, &home, &file).await, "the second start changes nothing");
        assert_eq!(std::fs::read(&path).expect("read"), bytes);
        assert_eq!(std::fs::metadata(&path).expect("metadata").modified().expect("modified"), modified);
    }

    #[tokio::test]
    async fn nothing_to_do_leaves_bytes_and_time_unchanged() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("config.yml");
        let home = dir.path().to_string_lossy().into_owned();
        let original = format!("{API}custom_stream_response:\n  enabled: false\n");
        std::fs::write(&path, &original).expect("write");
        let bytes = std::fs::read(&path).expect("read");
        let modified = std::fs::metadata(&path).expect("metadata").modified().expect("modified");
        let config = ConfigDto::default();
        assert!(!move_config_blocks_in_file(&config, &home, &path.to_string_lossy()).await);
        assert_eq!(std::fs::read(&path).expect("read"), bytes);
        assert_eq!(std::fs::metadata(&path).expect("metadata").modified().expect("modified"), modified);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_failed_write_leaves_the_bytes_as_they_were() {
        use std::os::unix::fs::PermissionsExt;
        // The home directory stays writable so the backup directory is below
        // it; only the folder of the config file is read-only.
        let home_dir = tempfile::tempdir().expect("tempdir");
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("config.yml");
        let home = home_dir.path().to_string_lossy().into_owned();
        let original = format!("{API}custom_stream_response_enabled: false\n");
        std::fs::write(&path, &original).expect("write");
        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o555)).expect("read only dir");
        let config = ConfigDto::default();
        let written = move_config_blocks_in_file(&config, &home, &path.to_string_lossy()).await;
        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o755)).expect("writable dir");
        assert!(!written);
        assert_eq!(std::fs::read_to_string(&path).expect("read"), original);
    }

    #[test]
    fn inline_comment_on_dropped_flat_key_stays_as_its_own_comment_line() {
        let text = format!(
            "{API}custom_stream_response:\n  enabled: true\ncustom_stream_response_enabled: false # kept note\n"
        );
        let expected = format!("{API}custom_stream_response:\n  enabled: true\n# kept note\n");
        let moved = moved_text(&text).expect("moved").expect("something to move");
        assert_eq!(moved, expected);
        assert_eq!(parse_config(&moved).expect("parses"), parse_config(&text).expect("parses"));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn read_only_file_in_writable_dir_stays_unchanged() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("config.yml");
        let home = dir.path().to_string_lossy().into_owned();
        let backup = dir.path().join("data").join("backup");
        let original = format!("{API}custom_stream_response_enabled: false\ninterner_gc_interval_secs: 30\n");
        std::fs::write(&path, &original).expect("write");
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o444)).expect("read only file");
        let modified = std::fs::metadata(&path).expect("metadata").modified().expect("modified");
        let config =
            ConfigDto { storage_dir: Some("data".to_string()), auto_write_config_files: true, ..ConfigDto::default() };
        let written = move_config_blocks_in_file(&config, &home, &path.to_string_lossy()).await;
        let mode = std::fs::metadata(&path).expect("metadata").permissions().mode() & 0o777;
        let after_modified = std::fs::metadata(&path).expect("metadata").modified().expect("modified");
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).expect("writable file");
        assert!(!written);
        assert_eq!(std::fs::read_to_string(&path).expect("read"), original);
        assert_eq!(mode, 0o444);
        assert_eq!(after_modified, modified);
        assert!(!backup.exists());
    }

    #[test]
    fn sample_config_and_userfile_ship_no_usable_credentials() {
        let config_dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../config");
        let config_yaml = std::fs::read_to_string(config_dir.join("config.yml")).expect("sample config.yml");
        // Parsed without env resolution, so the result does not depend on the test environment.
        let parsed: ConfigDto = shared::utils::yaml_from_reader(config_yaml.as_bytes()).expect("sample config parses");
        let secret = parsed.web_ui.and_then(|ui| ui.auth).map(|auth| auth.secret);
        assert_eq!(secret.as_deref(), Some("${env:TULIPROX_WEB_SECRET}"));

        let user_txt = std::fs::read_to_string(config_dir.join("user.txt")).expect("sample user.txt");
        let active_lines: Vec<&str> =
            user_txt.lines().map(str::trim).filter(|line| !line.is_empty() && !line.starts_with('#')).collect();
        assert!(active_lines.is_empty(), "sample user.txt must not ship active accounts: {active_lines:?}");
    }
}
