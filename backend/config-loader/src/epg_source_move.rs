//! Moves the EPG sources of the inputs in `source.yml` into `epg_sources`, once at the start.
//!
//! The file is changed as text where possible, so comments and env references stay.

use crate::source_patch::{
    apply_scalar_edits, detect_newline, flow_mapping_start_at, line_end_offset, parse_and_validate_patched_text,
    sibling_key_indent, span_byte_range, FlowScopeScanner, TextEdit,
};
use log::{info, warn};
use serde_saphyr::Spanned;
use shared::{
    error::TuliproxError,
    model::{ConfigDto, EpgSourceDto, NamedEpgSourceDto, SourcesConfigDto},
};
use std::{collections::HashSet, ops::Range, path::Path};
use tuliprox_core::{model::Config, utils::EnvResolvingReader};

#[derive(serde::Deserialize)]
struct Document {
    #[serde(default)]
    epg_sources: Option<Vec<NamedEntry>>,
    #[serde(default)]
    inputs: Vec<Input>,
}

#[derive(serde::Deserialize)]
struct NamedEntry {
    name: Spanned<String>,
}

#[derive(serde::Deserialize)]
struct Input {
    #[serde(default)]
    epg: Option<Epg>,
}

#[derive(serde::Deserialize)]
struct Epg {
    #[serde(default)]
    sources: Option<Vec<Source>>,
}

#[derive(serde::Deserialize)]
struct Source {
    #[serde(default)]
    url: Option<Spanned<String>>,
}

fn refused(reason: &str) -> TuliproxError { TuliproxError::Config(format!("source.yml: {reason}")) }

/// Moves the EPG sources in the file. A failure leaves the file as it is, the old form keeps working.
/// Returns whether the file was changed.
pub async fn move_epg_sources_in_file(config: &ConfigDto, home_path: &str, sources_file: &str) -> bool {
    let Ok(content) = tokio::fs::read(sources_file).await else { return false };
    let revision = blake3::hash(&content);
    let Ok(text) = String::from_utf8(content) else { return false };
    let moved = match moved_text(&text).await {
        Ok(Some(moved)) => moved,
        Ok(None) => return false,
        Err(err) => {
            warn!("The EPG sources of the inputs stay where they are: {err}");
            return false;
        }
    };
    if !config.auto_write_config_files {
        warn!("auto_write_config_files is off, the EPG sources of the inputs were not moved to epg_sources");
        return false;
    }
    if !crate::file_is_writable(Path::new(sources_file)).await {
        warn!("{sources_file} is read-only, the EPG sources of the inputs were not moved to epg_sources");
        return false;
    }
    let mut runtime = Config::from(config);
    runtime.prepare_directories(home_path);
    let backup_dir = runtime.get_backup_dir();
    match crate::write_config_text_file(sources_file, &backup_dir, &moved, "source.yml", Some(revision)).await {
        Ok(is_written) => {
            info!(
                "Moved the EPG sources of the inputs in {sources_file} to epg_sources, the old file is in {backup_dir}"
            );
            is_written
        }
        Err(err) => {
            warn!("The EPG sources of the inputs could not be moved: {err}");
            false
        }
    }
}

/// The file with moved EPG sources, `None` when there is nothing to move.
async fn moved_text(text: &str) -> Result<Option<String>, TuliproxError> {
    let parse_error = |err: &dyn std::fmt::Display| {
        refused(&format!(
            "can not be read without its env values: {}",
            shared::utils::sanitize_sensitive_info(&err.to_string())
        ))
    };
    let before: SourcesConfigDto = shared::utils::yaml_from_str(text).map_err(|err| parse_error(&err))?;
    let mut after = before.clone();
    if !after.move_epg_sources() {
        return Ok(None);
    }
    let edited = edited_text(text, &before, &after)
        .and_then(|edited| parse_and_validate_patched_text(&edited, &after).map(|()| edited));
    let moved = match edited {
        Ok(edited) => edited,
        Err(err) => {
            info!("source.yml is written new without its comments, they stay in the backup: {err}");
            let written = serde_saphyr::to_string(&after).map_err(|err| parse_error(&err))?;
            parse_and_validate_patched_text(&written, &after)?;
            written
        }
    };
    if guides(text).await? != guides(&moved).await? {
        return Err(refused("the moved EPG sources would not give the same guides"));
    }
    Ok(Some(moved))
}

/// What the inputs load, in order. Names and accounts are left out, the move adds them.
async fn guides(text: &str) -> Result<Vec<Vec<EpgSourceDto>>, TuliproxError> {
    let reader = EnvResolvingReader::new(std::io::BufReader::new(std::io::Cursor::new(text.as_bytes().to_vec())));
    let mut sources: SourcesConfigDto = shared::utils::yaml_from_reader(reader)
        .map_err(|_| refused("can not be read after its env values are resolved"))?;
    crate::prepare_sources_batch(&mut sources, true).await?;
    // A name can come from an env value, which the move does not see.
    let mut names = HashSet::new();
    if !sources.epg_sources.iter().flatten().all(|source| names.insert(source.name.trim())) {
        return Err(refused("two EPG sources would have the same name"));
    }
    let guides = sources.inputs.into_iter().map(|input| {
        let sources = input.epg.map(|epg| epg.t_sources).unwrap_or_default();
        sources.into_iter().map(|source| EpgSourceDto { t_name: None, t_input: None, ..source }).collect()
    });
    Ok(guides.collect())
}

fn edited_text(text: &str, before: &SourcesConfigDto, after: &SourcesConfigDto) -> Result<String, TuliproxError> {
    let document: Document = shared::utils::yaml_from_str(text).map_err(|_| refused("layout is not supported"))?;
    let mut edits = Vec::new();
    for ((spans, old), new) in document.inputs.iter().zip(&before.inputs).zip(&after.inputs) {
        let spans = spans.epg.iter().flat_map(|epg| epg.sources.iter().flatten());
        let old = old.epg.iter().flat_map(|epg| epg.sources.iter().flatten());
        let new = new.epg.iter().flat_map(|epg| epg.sources.iter().flatten());
        for ((span, old), new) in spans.zip(old).zip(new) {
            if old == new {
                continue;
            }
            let url = span.url.as_ref().ok_or_else(|| refused("an EPG source has no url"))?;
            edits.push(link_edit(text, &span_byte_range(url)?, new)?);
        }
    }
    let known = before.epg_sources.as_ref().map_or(0, Vec::len);
    let added = after.epg_sources.as_deref().unwrap_or_default().get(known..).unwrap_or_default();
    if !added.is_empty() {
        edits.push(entries_edit(text, document.epg_sources.as_deref(), added)?);
    }
    apply_scalar_edits(text, edits)
}

/// The comment of a line, without a `#` that belongs to a quoted text.
fn line_comment(line: &str) -> Option<&str> {
    let is_comment = |position: usize| {
        let before = &line[..position];
        (before.is_empty() || before.ends_with([' ', '\t']))
            && before.matches('"').count() % 2 == 0
            && before.matches('\'').count() % 2 == 0
    };
    line.match_indices('#').find(|(position, _)| is_comment(*position)).map(|(position, _)| line[position..].trim_end())
}

/// Replaces the source that owns `url` with `link`. Priority, logo choice and comments of a block item stay.
fn link_edit(text: &str, url: &Range<usize>, link: &EpgSourceDto) -> Result<TextEdit, TuliproxError> {
    let name = quoted(link.link_name().unwrap_or_default())?;
    if let Some(start) = flow_mapping_start_at(text, url) {
        let mut scanner = FlowScopeScanner::new(text);
        let end = text[url.end..]
            .match_indices('}')
            .map(|(offset, _)| url.end + offset + 1)
            .find(|end| {
                scanner.flow_mapping_start_at(end - 1) == Some(start)
                    && scanner.flow_mapping_start_at(*end) != Some(start)
            })
            .ok_or_else(|| refused("an EPG source is not closed"))?;
        let priority = if link.priority == 0 { String::new() } else { format!(", priority: {}", link.priority) };
        let logo = if link.logo_override { ", logo_override: true" } else { "" };
        let mut replacement = format!("{{source: {name}{priority}{logo}");
        let comments: Vec<_> = text[start..end].lines().filter_map(line_comment).collect();
        if !comments.is_empty() {
            let newline = detect_newline(text);
            let line_start = text[..start].rfind('\n').map_or(0, |found| found + 1);
            let indent = " ".repeat(text[line_start..start].chars().count() + 2);
            let line_break = format!("{newline}{indent}");
            for comment in comments {
                replacement.push_str(&line_break);
                replacement.push_str(comment);
            }
            replacement.push_str(&line_break);
        }
        replacement.push('}');
        return Ok(TextEdit { range: start..end, replacement });
    }

    let item = block_item(text, url.start)?;
    let key_indent = sibling_key_indent(text, item.start);
    let newline = detect_newline(text);
    let behind_url = text[url.end..line_end_offset(text, url.end)].trim_end();
    let comment = behind_url.find(" #").map_or("", |found| &behind_url[found..]);
    let mut kept = vec![format!("source: {name}{comment}{newline}")];
    let mut is_dropping = false;
    for (index, line) in text[item.clone()].split_inclusive('\n').enumerate() {
        let content = if index == 0 { &line[key_indent.min(line.len())..] } else { line.trim_start_matches(' ') };
        let indent = line.len() - content.len();
        if content.starts_with('#') {
            kept.push(content.to_string());
            continue;
        }
        if content.trim().is_empty() {
            continue;
        }
        if indent == key_indent {
            is_dropping = !(content.starts_with("priority:") || content.starts_with("logo_override:"));
        }
        if !is_dropping {
            kept.push(content.to_string());
        }
    }
    let first_line = &text[item.start..item.start + key_indent];
    let mut replacement = first_line.to_string();
    replacement.push_str(&kept.join(&" ".repeat(key_indent)));
    if !text[item.clone()].ends_with('\n') {
        replacement.truncate(replacement.trim_end().len());
    }
    Ok(TextEdit { range: item, replacement })
}

/// The lines of the block sequence item that holds `position`, without the blank lines and comments behind it.
fn block_item(text: &str, position: usize) -> Result<Range<usize>, TuliproxError> {
    let line_start = |position: usize| text[..position].rfind('\n').map_or(0, |found| found + 1);
    let key_indent = sibling_key_indent(text, position);
    let mut start = line_start(position);
    loop {
        let line = &text[start..line_end_offset(text, start)];
        let content = line.trim_start_matches(' ');
        if content.starts_with("- ") && sibling_key_indent(text, start) == key_indent {
            break;
        }
        let indent = line.len() - content.len();
        if start == 0 || (indent < key_indent && !content.trim().is_empty() && !content.starts_with('#')) {
            return Err(refused("the layout of an EPG source is not supported"));
        }
        start = line_start(start - 1);
    }
    let dash = text[start..].chars().take_while(|c| *c == ' ').count();
    let mut end = line_end_offset(text, start);
    let mut next = end;
    while next < text.len() {
        let line = &text[next..line_end_offset(text, next)];
        let content = line.trim_start_matches(' ');
        let is_filler = content.trim().is_empty() || content.starts_with('#');
        if !is_filler && line.len() - content.len() <= dash {
            break;
        }
        next += line.len();
        if !is_filler {
            end = next;
        }
    }
    Ok(start..end)
}

/// Adds `added` to `epg_sources`, or puts a new section before `inputs`.
fn entries_edit(
    text: &str,
    existing: Option<&[NamedEntry]>,
    added: &[NamedEpgSourceDto],
) -> Result<TextEdit, TuliproxError> {
    let newline = detect_newline(text);
    let yaml = serde_saphyr::to_string(&added).map_err(|_| refused("the new EPG sources can not be written"))?;
    let lines = |indent: usize| -> String {
        let indent = " ".repeat(indent);
        yaml.lines().flat_map(|line| [indent.as_str(), line, newline]).collect()
    };
    if let Some(last) = existing.and_then(<[NamedEntry]>::last) {
        let name = span_byte_range(&last.name)?;
        if flow_mapping_start_at(text, &name).is_some() && !text[..name.start].contains('\n') {
            return Err(refused("the layout of epg_sources is not supported"));
        }
        let item = match flow_mapping_start_at(text, &name) {
            // `- {name: ...}` on its own lines.
            Some(brace) => block_item(text, brace)?,
            None => block_item(text, name.start)?,
        };
        let dash = text[item.start..].chars().take_while(|c| *c == ' ').count();
        let separator = if text[..item.end].ends_with('\n') { "" } else { newline };
        return Ok(TextEdit { range: item.end..item.end, replacement: format!("{separator}{}", lines(dash)) });
    }
    if existing.is_some() || text.lines().any(|line| line.starts_with("epg_sources:")) {
        return Err(refused("epg_sources is empty"));
    }
    let mut position = if text.starts_with("inputs:") {
        0
    } else {
        text.find("\ninputs:").map(|found| found + 1).ok_or_else(|| refused("has no block of inputs"))?
    };
    // A comment directly above `inputs` belongs to it.
    while position > 0 {
        let above = text[..position - 1].rfind('\n').map_or(0, |found| found + 1);
        if !text[above..position].starts_with('#') {
            break;
        }
        position = above;
    }
    Ok(TextEdit { range: position..position, replacement: format!("epg_sources:{newline}{}{newline}", lines(2)) })
}

fn quoted(name: &str) -> Result<String, TuliproxError> {
    // JSON strings are YAML strings, and safe inside a flow mapping.
    serde_json::to_string(name).map_err(|_| refused("a name can not be written"))
}

/// Moves the EPG sources of `sources_file` when `config_file` allows automatic writes.
pub async fn move_epg_sources_at_start(config_file: &str, home_path: &str, sources_file: &str) {
    if !Path::new(sources_file).is_file() {
        return;
    }
    // A broken config is reported by the start that follows.
    if let Ok(config) = crate::read_config_file(config_file, true, false) {
        move_epg_sources_in_file(&config, home_path, sources_file).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SOURCES: &str = r#"# my providers
templates: []

# all inputs
inputs:
  - name: a   # first
    type: xtream
    url: http://a.invalid
    username: ${env:EPG_MOVE_USER}
    password: secret
    epg:
      sources:
        # guide of the provider
        - url: auto # best one
          priority: -2
        - type: xmltv
          url: "http://guide.invalid/x.xml?token=${env:EPG_MOVE_TOKEN}"
          # wins for logos
          logo_override: true

      smart_match:
        enabled: true
  - name: b
    type: xtream
    url: http://b.invalid
    username: u
    password: p
    epg: {sources: [{url: auto}, {url: 'http://guide.invalid/x.xml?token=${env:EPG_MOVE_TOKEN}', priority: 4}]}
# routing
sources: []
"#;

    #[tokio::test]
    async fn comments_inside_a_flow_mapping_stay() {
        let text = r"inputs:
  - name: a
    type: m3u
    url: http://a.invalid/list.m3u
    epg:
      sources:
        - {
            # the good one
            url: 'http://guide.invalid/x.xml#part', # all channels
            priority: 3
          }
        - {url: '${env:GUIDE}'}
sources: []
";
        let expected = r#"epg_sources:
  - name: guide.invalid
    type: xmltv
    url: http://guide.invalid/x.xml#part

inputs:
  - name: a
    type: m3u
    url: http://a.invalid/list.m3u
    epg:
      sources:
        - {source: "guide.invalid", priority: 3
            # the good one
            # all channels
            }
        - {url: '${env:GUIDE}'}
sources: []
"#;
        let before = shared::utils::yaml_from_str(text).expect("sources");
        let mut after: SourcesConfigDto = Clone::clone(&before);
        assert!(after.move_epg_sources());
        assert_eq!(edited_text(text, &before, &after).expect("edited"), expected);
        parse_and_validate_patched_text(expected, &after).expect("same configuration");
    }

    #[tokio::test]
    async fn the_move_keeps_comments_references_and_guides() {
        let moved = moved_text(SOURCES).await.expect("moved").expect("something to move");
        let expected = r#"# my providers
templates: []

epg_sources:
  - name: a_epg
    type: xmltv
    url: auto
    input: a
  - name: guide.invalid
    type: xmltv
    url: http://guide.invalid/x.xml?token=${env:EPG_MOVE_TOKEN}
  - name: b_epg
    type: xmltv
    url: auto
    input: b

# all inputs
inputs:
  - name: a   # first
    type: xtream
    url: http://a.invalid
    username: ${env:EPG_MOVE_USER}
    password: secret
    epg:
      sources:
        # guide of the provider
        - source: "a_epg" # best one
          priority: -2
        - source: "guide.invalid"
          # wins for logos
          logo_override: true

      smart_match:
        enabled: true
  - name: b
    type: xtream
    url: http://b.invalid
    username: u
    password: p
    epg: {sources: [{source: "b_epg"}, {source: "guide.invalid", priority: 4}]}
# routing
sources: []
"#;
        assert_eq!(moved, expected);
        assert_eq!(guides(&moved).await.expect("guides"), guides(SOURCES).await.expect("guides"));
        assert_eq!(moved_text(&moved).await.expect("second run"), None);

        let windows = moved_text(&SOURCES.replace('\n', "\r\n")).await.expect("moved").expect("something to move");
        assert_eq!(windows, expected.replace('\n', "\r\n"));
    }

    #[tokio::test]
    async fn new_entries_follow_the_existing_ones() {
        let text = "epg_sources:\n- name: guide\n  url: http://x.invalid/x.xml\n  # fast\n  cache_duration: 1h\n\n\
                    inputs:\n- name: a\n  type: m3u\n  url: http://a.invalid/a.m3u\n  epg:\n    sources:\n\
                    \x20   - source: guide\n    - url: /data/own.xml\nsources: []";
        let moved = moved_text(text).await.expect("moved").expect("something to move");
        assert_eq!(
            moved,
            "epg_sources:\n- name: guide\n  url: http://x.invalid/x.xml\n  # fast\n  cache_duration: 1h\n\
             - name: own.xml\n  type: xmltv\n  url: /data/own.xml\n\n\
             inputs:\n- name: a\n  type: m3u\n  url: http://a.invalid/a.m3u\n  epg:\n    sources:\n\
             \x20   - source: guide\n    - source: \"own.xml\"\nsources: []"
        );
    }

    #[tokio::test]
    async fn a_name_from_an_env_value_is_not_used_twice() {
        // Without a value the reference stays as it is, `PATH` always has one.
        let name = std::env::var("PATH").expect("PATH");
        let text = format!(
            "epg_sources:\n- name: ${{env:PATH}}\n  url: http://x.invalid/x.xml\n- name: '{name}'\n  url: /data/a.xml\n\
             inputs:\n- name: a\n  type: m3u\n  url: http://a.invalid/a.m3u\n  epg:\n    sources:\n\
             \x20   - url: /data/own.xml\nsources: []\n"
        );
        let err = moved_text(&text).await.expect_err("the same start would refuse the file");
        assert!(err.to_string().contains("same name"), "{err}");
    }

    #[tokio::test]
    async fn an_unusual_layout_is_written_new_with_the_same_guides() {
        let text = "x-epg: &epg {sources: [{url: http://x.invalid/x.xml, priority: 1}]}\n";
        assert!(moved_text(text).await.is_err(), "unknown keys are refused");

        let text = "sources: []\ninputs: [{name: a, type: m3u, url: 'http://a.invalid/a.m3u', epg: &epg {sources: \
                    [{url: 'http://x.invalid/x.xml', priority: 1}]}}, {name: b, type: m3u, url: \
                    'http://b.invalid/b.m3u', epg: *epg}]\n";
        let moved = moved_text(text).await.expect("moved").expect("something to move");
        let sources: SourcesConfigDto = shared::utils::yaml_from_str(&moved).expect("sources");
        assert_eq!(sources.epg_sources.expect("entries").len(), 1);
        let guides = guides(&moved).await.expect("guides");
        assert_eq!((guides[0].len(), guides[0][0].priority), (1, 1));
        assert_eq!(guides[0], guides[1]);
    }

    #[tokio::test]
    async fn the_file_is_only_written_when_automatic_writes_are_on_and_a_copy_is_kept() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("source.yml");
        let home = dir.path().to_string_lossy().into_owned();
        // The default backup directory is below the storage directory, like after the start.
        let backup = dir.path().join("data").join("backup");
        std::fs::write(&path, SOURCES).expect("write");
        let file = path.to_string_lossy().into_owned();
        let mut config =
            ConfigDto { storage_dir: Some("data".to_string()), auto_write_config_files: false, ..ConfigDto::default() };

        assert!(!move_epg_sources_in_file(&config, &home, &file).await);
        assert_eq!(std::fs::read_to_string(&path).expect("read"), SOURCES);
        assert!(!backup.exists());

        config.auto_write_config_files = true;
        assert!(move_epg_sources_in_file(&config, &home, &file).await);
        assert_ne!(std::fs::read_to_string(&path).expect("read"), SOURCES);
        let copies: Vec<_> =
            std::fs::read_dir(&backup).expect("backup").map(|entry| entry.expect("entry").path()).collect();
        assert_eq!(copies.len(), 1);
        assert_eq!(std::fs::read_to_string(&copies[0]).expect("copy"), SOURCES);
        assert!(!move_epg_sources_in_file(&config, &home, &file).await, "the second start changes nothing");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn read_only_file_in_writable_dir_stays_unchanged() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("source.yml");
        let home = dir.path().to_string_lossy().into_owned();
        let backup = dir.path().join("data").join("backup");
        std::fs::write(&path, SOURCES).expect("write");
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o444)).expect("read only file");
        let modified = std::fs::metadata(&path).expect("metadata").modified().expect("modified");
        let config =
            ConfigDto { storage_dir: Some("data".to_string()), auto_write_config_files: true, ..ConfigDto::default() };
        let written = move_epg_sources_in_file(&config, &home, &path.to_string_lossy()).await;
        let mode = std::fs::metadata(&path).expect("metadata").permissions().mode() & 0o777;
        let after_modified = std::fs::metadata(&path).expect("metadata").modified().expect("modified");
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).expect("writable file");
        assert!(!written);
        assert_eq!(std::fs::read_to_string(&path).expect("read"), SOURCES);
        assert_eq!(mode, 0o444);
        assert_eq!(after_modified, modified);
        assert!(!backup.exists());
    }
}
