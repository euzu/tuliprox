//! Keeps `${env:VAR}` references in a config file when the file is rewritten
//! from a config whose values are already resolved.
//!
//! The file is read once, as written and with references resolved. A value
//! whose wanted form still equals the resolved form takes the reference as
//! written in the file back. A changed value is written as entered.

use serde::{de::DeserializeOwned, Serialize};
use serde_json::{Map, Value};
use shared::error::TuliproxError;
use std::{
    collections::{HashMap, HashSet},
    io::{Cursor, Read},
    sync::Arc,
};
use tuliprox_core::utils::{file_reader, resolve_env_var};

/// Mark in front of a value of the file that holds an env reference. The
/// YAML text that belongs in the file follows it.
pub(crate) const ENV_SCALAR_MARK: char = '\u{FDD0}';
/// Mark in front of a value whose env reference fits no YAML form. The raw
/// reference follows it. Only an error when the value stays in the written
/// config, so a changed or deleted field never fails the save for it.
pub(crate) const ENV_SCALAR_UNMARKABLE: char = '\u{FDD1}';
pub(crate) const ENV_SCALAR_TOKEN: &str = "tuliprox-env-scalar-";

pub(crate) fn has_unmarkable_env_scalar(value: &Value) -> bool {
    match value {
        Value::String(text) => text.strip_prefix(ENV_SCALAR_UNMARKABLE).is_some_and(|scalar| scalar.contains("${env:")),
        Value::Array(items) => items.iter().any(has_unmarkable_env_scalar),
        Value::Object(fields) => fields.values().any(has_unmarkable_env_scalar),
        Value::Null | Value::Bool(_) | Value::Number(_) => false,
    }
}

/// The value that a YAML text with env references loads as. No error text
/// leaves this function, because it can show a resolved secret.
fn load_env_scalar(yaml: &str) -> Option<Value> {
    let resolved = format!("value: {}\n", resolve_env_var(yaml));
    let mut loaded: Value = shared::utils::yaml_from_reader(resolved.as_bytes()).ok()?;
    loaded.get_mut("value").map(Value::take)
}

/// Every key a DTO reads under another name: serde aliases and the old flat
/// keys of `ConfigDto`, plus the aliases nested under it, `SourcesConfigDto`,
/// and `PlansConfigDto`. `ApiProxyConfigDto` and its nested DTOs have none.
/// A path names one object; `*` stands for one list entry. The reference of
/// the old key moves to the new place when the value there did not change.
pub(crate) const ENV_RENAMES: &[(&[&str], &[&str])] = &[
    (&["working_dir"], &["storage_dir"]),
    (&["custom_stream_response_path"], &["custom_stream_response", "path"]),
    (&["custom_stream_response_timeout_secs"], &["custom_stream_response", "timeout_secs"]),
    (&["custom_stream_response_enabled"], &["custom_stream_response", "enabled"]),
    (&["custom_stream_response_error_status"], &["custom_stream_response", "error_status"]),
    (&["interner_gc_interval_secs"], &["interner_gc", "interval_secs"]),
    (&["interner_gc_min_pool_size"], &["interner_gc", "min_pool_size"]),
    (&["reverse_proxy", "cache", "dir"], &["reverse_proxy", "cache", "directory"]),
    (&["library", "supported_extensions"], &["library", "supported_vod_extensions"]),
    (&["video", "recording", "quota", "default_private_bytes"], &["video", "recording", "quota", "default_private"]),
    (&["video", "recording", "quota", "per_user_bytes"], &["video", "recording", "quota", "per_user"]),
    (&["video", "recording", "quota", "shared_bytes"], &["video", "recording", "quota", "shared"]),
    (&["schedules", "*", "task_type"], &["schedules", "*", "type"]),
    (&["inputs", "*", "options", "xtream_skip_live"], &["inputs", "*", "options", "skip_live"]),
    (&["inputs", "*", "options", "stalker_skip_live"], &["inputs", "*", "options", "skip_live"]),
    (&["inputs", "*", "options", "xtream_skip_vod"], &["inputs", "*", "options", "skip_vod"]),
    (&["inputs", "*", "options", "stalker_skip_vod"], &["inputs", "*", "options", "skip_vod"]),
    (&["inputs", "*", "options", "xtream_skip_series"], &["inputs", "*", "options", "skip_series"]),
    (&["inputs", "*", "options", "stalker_skip_series"], &["inputs", "*", "options", "skip_series"]),
    (&["inputs", "*", "options", "resolve_live"], &["inputs", "*", "options", "probe_live"]),
    (
        &["inputs", "*", "options", "resolve_live_interval_hours"],
        &["inputs", "*", "options", "probe_live_interval_hours"],
    ),
    (&["inputs", "*", "staged", "provider"], &["inputs", "*", "staged", "for_input"]),
    (
        &["sources", "*", "targets", "*", "output", "*", "trakt", "api", "key"],
        &["sources", "*", "targets", "*", "output", "*", "trakt", "api", "api_key"],
    ),
    (
        &["sources", "*", "targets", "*", "curation", "trakt", "api", "key"],
        &["sources", "*", "targets", "*", "curation", "trakt", "api", "api_key"],
    ),
    (&["plans", "*", "trial", "duration"], &["plans", "*", "expiry"]),
];

/// The reference text of a marked or unmarkable raw value, without the mark.
fn plain_ref_text(text: &str) -> Option<&str> {
    text.strip_prefix(ENV_SCALAR_MARK)
        .or_else(|| text.strip_prefix(ENV_SCALAR_UNMARKABLE))
        .filter(|plain| plain.contains("${env:"))
}

/// Whether the marked text loads as the plain reference text, quotes aside.
/// The wanted text has no quotes, the file text can carry them.
fn same_ref_text(marked: &str, wanted: &str) -> bool {
    plain_ref_text(marked).and_then(load_plain_scalar).is_some_and(|loaded| loaded.as_str() == Some(wanted))
}

/// The block scalar form of `text`, or `None` when a block cannot hold it.
/// Chomping follows the trailing newlines of the text.
fn block_style(text: &str) -> Option<String> {
    if text.contains('\t') {
        return None;
    }
    let trailing = text.bytes().rev().take_while(|byte| *byte == b'\n').count();
    let body = text.trim_end_matches('\n');
    let header = match trailing {
        0 => "|-",
        1 => "|",
        _ => "|+",
    };
    let mut style = String::from(header);
    for line in body.split('\n') {
        style.push_str("\n  ");
        style.push_str(line);
    }
    for _ in 1..trailing {
        style.push('\n');
    }
    Some(style)
}

/// Whether the file holds this block scalar: its header and right below it the same lines, at any indent.
fn block_style_in_file(style: &str, file: &str) -> bool {
    let mut style_lines = style.split('\n');
    let Some(header) = style_lines.next() else { return false };
    let expected_body: Vec<&str> =
        style_lines.map(|line| if line.is_empty() { "" } else { line.strip_prefix("  ").unwrap_or(line) }).collect();
    let file_lines: Vec<&str> = file.split('\n').map(|line| line.strip_suffix('\r').unwrap_or(line)).collect();
    for (index, line) in file_lines.iter().enumerate() {
        let trimmed = line.trim_end();
        if trimmed != header && !trimmed.ends_with(&format!(" {header}")) {
            continue;
        }
        let Some(candidate) = file_lines.get(index + 1..index + 1 + expected_body.len()) else { continue };
        let mut block_indent: Option<usize> = None;
        let matches_body = expected_body.iter().zip(candidate).all(|(want, actual)| {
            if want.is_empty() {
                actual.trim().is_empty()
            } else {
                let indent = if let Some(indent) = block_indent {
                    indent
                } else {
                    let spaces = actual.len() - actual.trim_start_matches(' ').len();
                    if spaces == 0 {
                        return false;
                    }
                    block_indent = Some(spaces);
                    spaces
                };
                actual.get(..indent).is_some_and(|prefix| prefix.bytes().all(|byte| byte == b' '))
                    && actual.get(indent..) == Some(*want)
            }
        });
        if matches_body {
            return true;
        }
    }
    false
}

fn style_in_file(style: &str, file: &str) -> bool {
    if style.starts_with('|') {
        return block_style_in_file(style, file);
    }
    file.contains(style)
}

/// Marks a reference the user entered in this save. The first style that
/// loads as the resolved text wins, so a value such as `k: v` or `secret #1`
/// stays quoted in the file and reads back as one scalar.
fn mark_user_env_text(text: &str) -> String {
    let resolved = Value::String(resolve_env_var(text));
    let double = Value::from(text).to_string();
    let single = format!("'{}'", text.replace('\'', "''"));
    let mut styles = vec![text.to_string(), double, single];
    if let Some(block) = block_style(text) {
        styles.push(block);
    }
    for style in styles {
        if load_env_scalar(&style).as_ref() == Some(&resolved) {
            return format!("{ENV_SCALAR_MARK}{style}");
        }
    }
    format!("{ENV_SCALAR_UNMARKABLE}{text}")
}

/// Marks every text that still holds a reference and carries no mark yet.
/// This runs after the merge, so a reference typed into a new field, a new
/// list entry or a first save is quoted the same way as a restored one.
pub(crate) fn mark_remaining_user_refs(value: &mut Value) {
    match value {
        Value::String(text)
            if text.contains("${env:")
                && !text.starts_with(ENV_SCALAR_MARK)
                && !text.starts_with(ENV_SCALAR_UNMARKABLE) =>
        {
            *text = mark_user_env_text(text);
        }
        Value::Array(items) => items.iter_mut().for_each(mark_remaining_user_refs),
        Value::Object(fields) => fields.values_mut().for_each(mark_remaining_user_refs),
        _ => {}
    }
}

/// Counts leading indentation up to the YAML key, including sequence `- ` markers.
fn block_indent_len(prefix: &str) -> usize {
    let bytes = prefix.as_bytes();
    let mut pos = 0;
    while pos < bytes.len() {
        if bytes[pos] == b' ' {
            pos += 1;
        } else if bytes.get(pos..pos + 2) == Some(b"- ") {
            pos += 2;
        } else {
            break;
        }
    }
    pos
}

/// Puts the collected scalar texts back in place of their tokens. A block
/// scalar takes the indent of the line that holds its token.
pub(crate) fn replace_env_scalars(text: &str, scalars: &[String]) -> String {
    let mut text = text.to_string();
    for (index, scalar) in scalars.iter().enumerate() {
        let token = env_scalar_token(index);
        if scalar.starts_with('|') {
            let Some(at) = text.find(&token) else { continue };
            let line_start = text[..at].rfind('\n').map_or(0, |pos| pos + 1);
            let indent = " ".repeat(block_indent_len(&text[line_start..at]));
            let mut replacement = String::new();
            // Split keeps the empty segment after a trailing newline, so a
            // `|+` block keeps its last blank line.
            let mut lines = scalar.split('\n');
            if let Some(header) = lines.next() {
                replacement.push_str(header);
            }
            for line in lines {
                replacement.push('\n');
                if !line.is_empty() {
                    replacement.push_str(&indent);
                    replacement.push_str(line);
                }
            }
            text.replace_range(at..at + token.len(), &replacement);
        } else {
            text = text.replace(&token, scalar);
        }
    }
    text
}

/// Replaces every value with an env reference by its mark and its YAML text.
/// References are replaced before the YAML is parsed, so the quotes decide how
/// a value such as `secret #1` is read. Only a text that loads as the same value
/// as in the file is taken, and quotes found in the file come first. When no
/// text does, the value keeps the raw reference behind the unmarkable mark;
/// the save refuses it only when the value stays in the written config.
pub(crate) fn mark_env_scalars(raw: &mut Value, resolved: &Value, file: &str) {
    match raw {
        Value::String(text) if text.contains("${env:") => {
            let double = Value::from(text.as_str()).to_string();
            let single = format!("'{}'", text.replace('\'', "''"));
            let mut styles = Vec::new();
            let mut deferred = Vec::new();
            for style in [double, single] {
                if style_in_file(&style, file) {
                    styles.push(style);
                } else {
                    deferred.push(style);
                }
            }
            styles.push(text.clone());
            styles.extend(deferred);
            if let Some(block) = block_style(text) {
                if style_in_file(&block, file) {
                    styles.insert(0, block);
                } else {
                    styles.push(block);
                }
            }
            match styles.iter().find(|style| load_env_scalar(style).as_ref() == Some(resolved)) {
                Some(style) => *text = format!("{ENV_SCALAR_MARK}{style}"),
                None => *text = format!("{ENV_SCALAR_UNMARKABLE}{text}"),
            }
        }
        Value::Array(items) => {
            for (index, item) in items.iter_mut().enumerate() {
                if let Some(resolved) = resolved.get(index) {
                    mark_env_scalars(item, resolved, file);
                }
            }
        }
        Value::Object(fields) => {
            for (key, field) in fields.iter_mut() {
                if let Some(resolved) = resolved.get(key) {
                    mark_env_scalars(field, resolved, file);
                }
            }
        }
        _ => {}
    }
}

pub(crate) fn env_scalar_token(index: usize) -> String { format!("{ENV_SCALAR_TOKEN}{index}-end") }

/// Replaces every marked value by a token and collects the YAML text that
/// belongs in its place.
pub(crate) fn take_env_scalars(value: &mut Value, scalars: &mut Vec<String>) {
    match value {
        Value::String(text) => {
            if let Some(scalar) = text.strip_prefix(ENV_SCALAR_MARK).filter(|scalar| scalar.contains("${env:")) {
                scalars.push(scalar.to_string());
                *text = env_scalar_token(scalars.len() - 1);
            }
        }
        Value::Array(items) => items.iter_mut().for_each(|item| take_env_scalars(item, scalars)),
        Value::Object(fields) => fields.values_mut().for_each(|field| take_env_scalars(field, scalars)),
        Value::Null | Value::Bool(_) | Value::Number(_) => {}
    }
}

fn contains_reserved_text(value: &Value) -> bool {
    match value {
        Value::String(text) => {
            text.contains(ENV_SCALAR_TOKEN) || text.contains(ENV_SCALAR_MARK) || text.contains(ENV_SCALAR_UNMARKABLE)
        }
        Value::Array(items) => items.iter().any(contains_reserved_text),
        Value::Object(fields) => fields.values().any(contains_reserved_text),
        Value::Null | Value::Bool(_) | Value::Number(_) => false,
    }
}

pub(crate) fn has_env_reference(value: &Value) -> bool {
    match value {
        Value::String(text) => text.contains("${env:"),
        Value::Array(items) => items.iter().any(has_env_reference),
        Value::Object(fields) => fields.values().any(has_env_reference),
        Value::Null | Value::Bool(_) | Value::Number(_) => false,
    }
}

/// Whether every scalar leaf of the value is a reference.
fn all_leaves_are_refs(value: &Value) -> bool {
    match value {
        Value::String(text) => plain_ref_text(text).is_some(),
        Value::Array(items) => items.iter().all(all_leaves_are_refs),
        Value::Object(fields) => fields.values().all(all_leaves_are_refs),
        Value::Null | Value::Bool(_) | Value::Number(_) => false,
    }
}

/// Position of a YAML error, with the field name for a missing field. The parser quotes the text around an
/// error, the values it stumbled over and unknown field names; all of them can be a password of the file, or
/// one that an env reference resolved to, and are left out.
pub(crate) fn yaml_error_without_content(err: &serde_saphyr::Error) -> String {
    let message = err.render_with_options(serde_saphyr::render_options! { snippets: serde_saphyr::SnippetMode::Off });
    // The parser takes the name of a missing field from the schema. Behind any other reason the same words can
    // come from a value of the file.
    let reason = if message.contains("unknown field `") {
        "unknown field".to_string()
    } else {
        message
            .split_once("missing field `")
            .filter(|(before, _)| !before.contains(['`', '"', '\'']) && !before.contains("invalid"))
            .and_then(|(_, rest)| rest.split_once('`'))
            .filter(|(name, _)| name.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-')))
            .map_or_else(
                || "invalid YAML or a value of the wrong type".to_string(),
                |(name, _)| format!("missing field `{name}`"),
            )
    };
    match err.location() {
        Some(location) => format!("{reason} at line {}, column {}", location.line(), location.column()),
        None => reason,
    }
}

/// Whether a resolved list entry and its wanted form are the same entry.
/// Normalization can rewrite the text: country codes change their case and
/// networks take their canonical address while a duplicate drops out.
fn same_list_entry(resolved: &str, wanted: &str) -> bool {
    let resolved = resolved.trim();
    let wanted = wanted.trim();
    resolved.eq_ignore_ascii_case(wanted)
        || shared::model::canonical_cidr(resolved)
            .is_some_and(|canonical| Some(canonical.as_str()) == shared::model::canonical_cidr(wanted).as_deref())
}

/// Whether a resolved entry and its wanted form are the same entry.
fn same_entry(resolved: &Value, wanted: &Value) -> bool {
    resolved == wanted
        || match (resolved.as_str(), wanted.as_str()) {
            (Some(resolved), Some(wanted)) => same_list_entry(resolved, wanted),
            _ => false,
        }
}

/// Whether two rules name a common network, which makes them the same rule after an edit of its other fields.
fn shares_network(resolved: &Value, wanted: &Value) -> bool {
    let networks = |rule: &Value| rule.get("networks").and_then(Value::as_array).cloned().unwrap_or_default();
    let wanted = networks(wanted);
    networks(resolved).iter().any(|network| wanted.iter().any(|other| same_entry(network, other)))
}

/// Whether two entries of `sources` read the same inputs.
fn same_inputs(resolved: &Value, wanted: &Value) -> bool {
    let inputs = resolved.get("inputs").and_then(Value::as_array).filter(|inputs| !inputs.is_empty());
    inputs.is_some() && inputs == wanted.get("inputs").and_then(Value::as_array)
}

/// Whether two entries of `sources` hold a target of the same name. They have no name of their own, and the ids of
/// their targets follow the position.
fn shares_target(resolved: &Value, wanted: &Value) -> bool {
    let names = |source: &Value| -> HashSet<String> {
        let targets = source.get("targets").and_then(Value::as_array);
        targets.into_iter().flatten().filter_map(|target| identity_value(target, "name")).collect()
    };
    !names(resolved).is_disjoint(&names(wanted))
}

/// The identity of a list entry under `key`: a name, or a number that is not
/// the unset zero of a not yet prepared entry.
fn identity_value(entry: &Value, key: &str) -> Option<String> {
    match entry.get(key) {
        Some(Value::String(text)) if !text.is_empty() => Some(format!("s:{text}")),
        Some(Value::Number(number)) if number.as_f64().is_some_and(|value| value != 0.0) => Some(format!("n:{number}")),
        _ => None,
    }
}

fn identities_are_unique(list: &[Value], key: &str) -> bool {
    let mut seen: HashSet<String> = HashSet::new();
    list.iter().all(|entry| identity_value(entry, key).is_some_and(|identity| seen.insert(identity)))
}

/// The identity key of a list: the first of `name`, `id` that every entry on
/// every side carries exactly once. A list whose identity is not unique
/// falls back to the value rules.
fn identity_key_for(raw: &[Value], resolved: &[Value], wanted: &[Value]) -> Option<&'static str> {
    ["name", "id"].into_iter().find(|key| [raw, resolved, wanted].iter().all(|list| identities_are_unique(list, key)))
}

/// Pairs the open entries that are related to exactly one open entry of the other side.
fn pair_related(
    resolved: &[Value],
    wanted: &[Value],
    used: &mut [bool],
    pairs: &mut [Option<usize>],
    related: fn(&Value, &Value) -> bool,
) {
    let open_wanted: Vec<usize> = (0..wanted.len()).filter(|index| pairs[*index].is_none()).collect();
    let open_resolved: Vec<usize> = (0..resolved.len()).filter(|index| !used[*index]).collect();
    for &wanted_index in &open_wanted {
        let mut candidates = open_resolved.iter().filter(|index| related(&resolved[**index], &wanted[wanted_index]));
        let (Some(&resolved_index), None) = (candidates.next(), candidates.next()) else { continue };
        let rivals = open_wanted.iter().filter(|index| related(&resolved[resolved_index], &wanted[**index]));
        if rivals.count() == 1 {
            used[resolved_index] = true;
            pairs[wanted_index] = Some(resolved_index);
        }
    }
}

/// Takes the references of `moved` for the values that changed against the own entry, whose literals and references
/// stay as they are.
fn take_moved_references(target: &mut Value, moved: &Value, own: Option<&Value>, wanted: Option<&Value>) {
    if own.is_some() && own == wanted {
        return;
    }
    match (target, moved) {
        (Value::Object(target), Value::Object(moved)) => {
            for (key, target) in target {
                let Some(moved) = moved.get(key) else { continue };
                let own = own.and_then(|value| value.get(key));
                take_moved_references(target, moved, own, wanted.and_then(|value| value.get(key)));
            }
        }
        (Value::Array(target), Value::Array(moved)) if target.len() == moved.len() => {
            let own = own.and_then(Value::as_array).map_or(&[][..], Vec::as_slice);
            let wanted = wanted.and_then(Value::as_array).map_or(&[][..], Vec::as_slice);
            // Outputs have no name, but at most one of each type.
            let by_type = || [own, wanted].iter().all(|list| identities_are_unique(list, "type")).then_some("type");
            let key = identity_key_for(own, own, wanted).or_else(by_type);
            for (index, (target, moved)) in target.iter_mut().zip(moved).enumerate() {
                let wanted = wanted.get(index);
                let own = match key.zip(wanted) {
                    Some((key, wanted)) => own.iter().find(|own| own.get(key) == wanted.get(key)),
                    None => own.get(index),
                };
                take_moved_references(target, moved, own, wanted);
            }
        }
        (target, moved) => {
            if has_env_reference(moved) && !has_env_reference(target) {
                target.clone_from(moved);
            }
        }
    }
}

/// Restores the references of a list into `target`. Entries pair up by their
/// identity first, then one to one by equal value, then by a common network,
/// the same inputs or a common target name, in this order and only when it is
/// the single candidate on both sides, so a new rule next to a changed one
/// takes nothing. Entries left over pair up in their order when
/// both sides hold the same number, so a changed entry still recurses and
/// each leaf decides; a different count can hold an added or removed entry.
/// A pair with equal values takes the raw spelling; a changed pair only
/// recurses, so a changed scalar never takes a reference and an unchanged
/// field of a changed entry keeps its own.
fn keep_env_list(
    target: &mut [Value],
    raw: &[Value],
    resolved: &[Value],
    wanted: &[Value],
    path: &mut Vec<String>,
    renames: &[(&[&str], &[&str])],
) {
    let mut used = vec![false; resolved.len()];
    let mut pairs: Vec<Option<usize>> = vec![None; wanted.len()];
    if let Some(key) = identity_key_for(raw, resolved, wanted) {
        let mut by_identity: HashMap<String, usize> = HashMap::new();
        for (index, entry) in resolved.iter().enumerate() {
            if let Some(identity) = identity_value(entry, key) {
                by_identity.insert(identity, index);
            }
        }
        for (wanted_index, entry) in wanted.iter().enumerate() {
            let paired = identity_value(entry, key)
                .and_then(|identity| by_identity.get(&identity).copied())
                .filter(|resolved_index| !used.get(*resolved_index).copied().unwrap_or(true));
            if let Some(resolved_index) = paired {
                if let Some(slot) = used.get_mut(resolved_index) {
                    *slot = true;
                }
                if let Some(pair) = pairs.get_mut(wanted_index) {
                    *pair = Some(resolved_index);
                }
            }
        }
    }
    for (wanted_item, pair) in wanted.iter().zip(&mut pairs) {
        if pair.is_some() {
            continue;
        }
        *pair = resolved.iter().zip(&used).position(|(resolved, used)| !used && same_entry(resolved, wanted_item));
        if let Some(resolved_index) = *pair {
            if let Some(slot) = used.get_mut(resolved_index) {
                *slot = true;
            }
        }
    }
    for related in [shares_network, same_inputs, shares_target] {
        pair_related(resolved, wanted, &mut used, &mut pairs, related);
    }
    let open_wanted: Vec<usize> = (0..wanted.len()).filter(|index| pairs[*index].is_none()).collect();
    let open_resolved: Vec<usize> = (0..resolved.len()).filter(|index| !used[*index]).collect();
    if !open_wanted.is_empty() && open_wanted.len() == open_resolved.len() {
        for (wanted_index, resolved_index) in open_wanted.iter().zip(&open_resolved) {
            if let Some(pair) = pairs.get_mut(*wanted_index) {
                *pair = Some(*resolved_index);
            }
        }
    }
    for (wanted_index, pair) in pairs.iter().enumerate() {
        let Some(resolved_index) = *pair else { continue };
        let (Some(target_item), Some(raw_item)) = (target.get_mut(wanted_index), raw.get(resolved_index)) else {
            continue;
        };
        let (resolved_item, wanted_item) = (&resolved[resolved_index], &wanted[wanted_index]);
        let raw_is_ref = raw_item.as_str().is_some_and(|text| text.contains("${env:"));
        if resolved_item == wanted_item && (!resolved_item.is_object() && !resolved_item.is_array() || raw_is_ref) {
            if has_env_reference(raw_item) {
                target_item.clone_from(raw_item);
            }
        } else {
            path.push("*".to_string());
            // Parts of a source can move to any other source, so all of them are searched for the values that its
            // own entry does not hold.
            let mut moved = wanted_item.get("targets").map(|_| target_item.clone());
            keep_env_references_inner(
                target_item,
                raw_item,
                Some(resolved_item),
                Some(wanted_item),
                &[],
                path,
                renames,
            );
            if let Some(moved) = moved.as_mut() {
                for index in (0..resolved.len()).filter(|index| *index != resolved_index) {
                    let Some(raw_item) = raw.get(index) else { continue };
                    keep_env_references_inner(
                        moved,
                        raw_item,
                        Some(&resolved[index]),
                        Some(wanted_item),
                        &[],
                        path,
                        renames,
                    );
                }
                take_moved_references(target_item, moved, Some(resolved_item), Some(wanted_item));
            }
            path.pop();
        }
    }
}

/// Restores the references of a list whose normalization dropped entries.
/// The positions no longer match, so the texts decide. This list may match
/// an entry loosely, because normalization rewrote its text.
fn keep_env_texts(target: &mut [Value], raw: &[Value]) {
    for target in target {
        let Some(text) = target.as_str() else { continue };
        let written = raw.iter().find(|raw| raw.as_str().is_some_and(|raw| same_ref_text(raw, text)));
        if let Some(raw) = written {
            target.clone_from(raw);
            continue;
        }
        if text.contains("${env:") {
            *target = Value::String(mark_user_env_text(text));
            continue;
        }
        let unchanged = raw.iter().find(|raw| {
            raw.as_str()
                .and_then(plain_ref_text)
                .and_then(load_env_scalar)
                .is_some_and(|raw| raw.as_str().is_some_and(|raw| same_list_entry(raw, text)))
        });
        if let Some(raw) = unchanged {
            target.clone_from(raw);
        }
    }
}

fn get_path<'a>(value: &'a Value, path: &[String]) -> Option<&'a Value> {
    let mut current = value;
    for key in path {
        current = current.get(key.as_str())?;
    }
    Some(current)
}

/// Sets the leaf at `path`, creating the objects on the way when absent.
fn set_path_create(target: &mut Value, path: &[String], new_value: Value) -> bool {
    let Some((last, parents)) = path.split_last() else { return false };
    let mut current = target;
    for key in parents {
        let Some(fields) = current.as_object_mut() else { return false };
        current = fields.entry(key.clone()).or_insert_with(|| Value::Object(Map::new()));
    }
    match current.as_object_mut() {
        Some(fields) => {
            fields.insert(last.clone(), new_value);
            true
        }
        None => false,
    }
}

fn path_matches(pattern: &[&str], path: &[String]) -> bool {
    pattern.len() == path.len()
        && pattern.iter().zip(path).all(|(part, segment)| *part == "*" || *part == segment.as_str())
}

/// Moves the references of renamed keys of this object to their serialized
/// place. A reference moves only when the new key is absent in the file, so
/// the old key fed the field, and the value there did not change. Returns
/// the old keys, which never come back as written.
fn keep_renamed_references(
    target: &mut Value,
    raw: &Value,
    resolved: Option<&Value>,
    wanted: Option<&Value>,
    path: &[String],
    renames: &[(&[&str], &[&str])],
) -> Vec<String> {
    let mut renamed_keys = Vec::new();
    if !raw.is_object() {
        return renamed_keys;
    }
    for (from, to) in renames {
        let prefix_len = path.len();
        if from.len() <= prefix_len
            || to.len() <= prefix_len
            || !path_matches(&from[..prefix_len], path)
            || !path_matches(&to[..prefix_len], path)
            || from[prefix_len] == to[prefix_len]
            || from[prefix_len..].contains(&"*")
            || to[prefix_len..].contains(&"*")
        {
            continue;
        }
        let from_relative: Vec<String> = from[prefix_len..].iter().map(std::string::ToString::to_string).collect();
        let Some(raw_value) = get_path(raw, &from_relative) else { continue };
        renamed_keys.push(from[prefix_len].to_string());
        if !has_env_reference(raw_value) {
            continue;
        }
        let to_relative: Vec<String> = to[prefix_len..].iter().map(std::string::ToString::to_string).collect();
        if to_relative.is_empty() || get_path(raw, &to_relative).is_some() {
            continue;
        }
        let resolved_leaf = resolved.and_then(|value| get_path(value, &to_relative));
        let wanted_leaf = wanted.and_then(|value| get_path(value, &to_relative));
        if resolved_leaf != wanted_leaf {
            continue;
        }
        set_path_create(target, &to_relative, raw_value.clone());
    }
    renamed_keys
}

/// Puts the env references of `raw` back into `target` for every field
/// whose wanted value still equals the resolved one. List entries pair up
/// by value, so an edit of one entry keeps the references of the others.
pub(crate) fn keep_env_references(target: &mut Value, raw: &Value, resolved: &Value, wanted: &Value, skip: &[&str]) {
    keep_env_references_inner(target, raw, Some(resolved), Some(wanted), skip, &mut Vec::new(), ENV_RENAMES);
}

fn keep_env_references_inner(
    target: &mut Value,
    raw: &Value,
    resolved: Option<&Value>,
    wanted: Option<&Value>,
    skip: &[&str],
    path: &mut Vec<String>,
    renames: &[(&[&str], &[&str])],
) {
    // An unchanged scalar takes the spelling of the file, also when the
    // reference stands in a number or boolean field.
    if let (Some(resolved), Some(wanted)) = (resolved, wanted) {
        let raw_is_ref = raw.as_str().is_some_and(|text| text.contains("${env:"));
        if resolved == wanted && (!resolved.is_object() && !resolved.is_array() || raw_is_ref) {
            if has_env_reference(raw) {
                target.clone_from(raw);
            }
            return;
        }
    }
    if target.is_string() {
        if let Some(wanted_text) = wanted.and_then(Value::as_str) {
            if raw.as_str().is_some_and(|raw_text| same_ref_text(raw_text, wanted_text)) {
                target.clone_from(raw);
                return;
            }
            if wanted_text.contains("${env:") {
                *target = Value::String(mark_user_env_text(wanted_text));
            }
        }
        return;
    }
    if let Some(target_items) = target.as_array_mut() {
        match (raw.as_array(), resolved.and_then(Value::as_array), wanted.and_then(Value::as_array)) {
            (Some(raw_items), Some(resolved_items), Some(wanted_items)) if raw_items.len() == resolved_items.len() => {
                keep_env_list(target_items, raw_items, resolved_items, wanted_items, path, renames);
            }
            (Some(raw_items), Some(resolved_items), Some(_)) if raw_items.len() != resolved_items.len() => {
                keep_env_texts(target_items, raw_items);
            }
            (Some(raw_items), _, _) => {
                for (index, target_item) in target_items.iter_mut().enumerate() {
                    let Some(raw_item) = raw_items.get(index) else { continue };
                    path.push("*".to_string());
                    keep_env_references_inner(
                        target_item,
                        raw_item,
                        resolved.and_then(|value| value.get(index)),
                        wanted.and_then(|value| value.get(index)),
                        &[],
                        path,
                        renames,
                    );
                    path.pop();
                }
            }
            _ => {}
        }
        return;
    }
    if target.is_object() && raw.is_object() {
        keep_env_object_fields(target, raw, resolved, wanted, skip, path, renames);
    }
}

fn keep_env_object_fields(
    target: &mut Value,
    raw: &Value,
    resolved: Option<&Value>,
    wanted: Option<&Value>,
    skip: &[&str],
    path: &mut Vec<String>,
    renames: &[(&[&str], &[&str])],
) {
    let renamed_keys = keep_renamed_references(target, raw, resolved, wanted, path, renames);
    let (Some(target_fields), Some(raw_fields)) = (target.as_object_mut(), raw.as_object()) else { return };
    for (key, raw_value) in raw_fields {
        if renamed_keys.iter().any(|renamed| renamed == key) {
            continue;
        }
        if path.is_empty() && skip.contains(&key.as_str()) {
            continue;
        }
        let resolved_child = resolved.and_then(|value| value.get(key.as_str()));
        let wanted_child = wanted.and_then(|value| value.get(key.as_str()));
        match (resolved_child, wanted_child) {
            (Some(resolved_child), Some(wanted_child)) => {
                if let Some(target_child) = target_fields.get_mut(key) {
                    path.push(key.clone());
                    keep_env_references_inner(
                        target_child,
                        raw_value,
                        Some(resolved_child),
                        Some(wanted_child),
                        &[],
                        path,
                        renames,
                    );
                    path.pop();
                } else if resolved_child == wanted_child
                    && !raw_value.is_object()
                    && !raw_value.is_array()
                    && has_env_reference(raw_value)
                {
                    target_fields.insert(key.clone(), raw_value.clone());
                }
            }
            (None, Some(wanted_child)) => {
                if let Some(target_child) = target_fields.get_mut(key) {
                    path.push(key.clone());
                    keep_env_references_inner(target_child, raw_value, None, Some(wanted_child), &[], path, renames);
                    path.pop();
                }
            }
            // Skipped at its default on both sides: put the value back as
            // written when it holds only references, so a reference inside
            // it stays in the file. A mixed object stays away, so a block
            // the user deleted is not written back.
            (None, None) => {
                if has_env_reference(raw_value) && all_leaves_are_refs(raw_value) {
                    target_fields.insert(key.clone(), raw_value.clone());
                }
            }
            (Some(_), None) => {}
        }
    }
}

/// Reads a config file once and parses it as written and with env references
/// resolved. The two results pair up by position; the file as written stays
/// untyped, because a reference can stand for a number. `Ok(None)` only when
/// the file does not exist (or, when `blank_is_missing`, holds no content).
pub(crate) fn read_raw_and_resolved<T>(
    file: &str,
    label: &str,
    blank_is_missing: bool,
) -> Result<Option<(Value, T)>, TuliproxError>
where
    T: DeserializeOwned,
{
    let content = match std::fs::read(file) {
        Ok(content) => content,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(TuliproxError::Config(format!("can't read {label} file {file}: {err}"))),
    };
    let mut text = String::new();
    file_reader(Cursor::new(content.as_slice()))
        .read_to_string(&mut text)
        .map_err(|err| TuliproxError::Config(format!("can't read {label} file {file}: {err}")))?;
    if blank_is_missing && text.trim().is_empty() {
        return Ok(None);
    }
    // The parser quotes the text around an error, which can hold a plain or resolved password here.
    let syntax_error = |err: serde_saphyr::Error| {
        TuliproxError::Config(format!("can't read {label} file {file}: {}", yaml_error_without_content(&err)))
    };
    let mut raw: Value = shared::utils::yaml_from_reader(text.as_bytes()).map_err(syntax_error)?;
    let resolved_text = resolve_env_var(&text);
    let resolved: T = shared::utils::yaml_from_reader(resolved_text.as_bytes()).map_err(syntax_error)?;
    let untyped: Value = shared::utils::yaml_from_reader(resolved_text.as_bytes()).map_err(syntax_error)?;
    mark_env_scalars(&mut raw, &untyped, &text);
    Ok(Some((raw, resolved)))
}

/// Reads a config file on untyped values: as written and with references
/// resolved, then mixed. The resolved value wins everywhere, except under
/// `written_paths`, where a reference text keeps the form as written,
/// whatever type it resolves to. A blank file is the default config.
/// The mixed value is then deserialized as the DTO, without preparation.
pub(crate) fn read_mixed_dto<T>(file: &str, label: &str, written_paths: &[&[&str]]) -> Result<T, TuliproxError>
where
    T: DeserializeOwned + Default,
{
    let content =
        std::fs::read(file).map_err(|err| TuliproxError::Config(format!("can't read {label} file {file}: {err}")))?;
    let mut text = String::new();
    file_reader(Cursor::new(content.as_slice()))
        .read_to_string(&mut text)
        .map_err(|err| TuliproxError::Config(format!("can't read {label} file {file}: {err}")))?;
    if text.trim().is_empty() {
        return Ok(T::default());
    }
    // The parser quotes the text around an error, which can hold a plain or resolved password here.
    let syntax_error = |err: serde_saphyr::Error| {
        TuliproxError::Config(format!("can't read {label} file {file}: {}", yaml_error_without_content(&err)))
    };
    let raw: Value = shared::utils::yaml_from_reader(text.as_bytes()).map_err(syntax_error)?;
    let resolved_text = resolve_env_var(&text);
    let resolved: Value = shared::utils::yaml_from_reader(resolved_text.as_bytes()).map_err(syntax_error)?;
    let mixed = mix_written_values(&raw, &resolved, &[], written_paths);
    let mixed_yaml = crate::config_to_yaml(&mixed)
        .map_err(|err| TuliproxError::Config(format!("can't read {label} file {file}: {err}")))?;
    shared::utils::yaml_from_reader(mixed_yaml.as_bytes()).map_err(syntax_error)
}

fn path_has_prefix(pattern: &[&str], path: &[&str]) -> bool {
    pattern.len() <= path.len() && pattern.iter().zip(path).all(|(part, segment)| *part == "*" || *part == *segment)
}

fn mix_written_values(raw: &Value, resolved: &Value, path: &[&str], written_paths: &[&[&str]]) -> Value {
    let written = written_paths.iter().any(|base| path_has_prefix(base, path));
    if written {
        if let Value::String(raw_text) = raw {
            if raw_text.contains("${env:") {
                return raw.clone();
            }
        }
    }
    match (raw, resolved) {
        (Value::Object(raw_fields), Value::Object(resolved_fields)) => {
            let mut mixed = Map::new();
            for (key, resolved_value) in resolved_fields {
                let mut child_path = path.to_vec();
                child_path.push(key.as_str());
                mixed.insert(
                    key.clone(),
                    match raw_fields.get(key) {
                        Some(raw_value) => mix_written_values(raw_value, resolved_value, &child_path, written_paths),
                        None => resolved_value.clone(),
                    },
                );
            }
            Value::Object(mixed)
        }
        (Value::Array(raw_items), Value::Array(resolved_items)) if raw_items.len() == resolved_items.len() => {
            let mut mixed = Vec::with_capacity(resolved_items.len());
            for (raw_item, resolved_item) in raw_items.iter().zip(resolved_items) {
                let mut child_path = path.to_vec();
                child_path.push("*");
                mixed.push(mix_written_values(raw_item, resolved_item, &child_path, written_paths));
            }
            Value::Array(mixed)
        }
        _ => resolved.clone(),
    }
}

fn to_value<T: ?Sized + Serialize>(config: &T) -> Result<Value, TuliproxError> {
    serde_json::to_value(config).map_err(|err| TuliproxError::Config(format!("Could not serialize config: {err}")))
}

/// The prepared form used for comparisons: defaults and normalization
/// applied. A DTO that fails validation still compares by these values.
fn prepared_value<T>(dto: &T, prepare: &(dyn Fn(&mut T) + Sync)) -> Result<Value, TuliproxError>
where
    T: Clone + Serialize,
{
    let mut prepared = dto.clone();
    prepare(&mut prepared);
    to_value(&prepared)
}

/// Replaces every text that holds a reference by its resolved text. This
/// resolving cannot break the YAML, unlike resolving the serialized text.
pub(crate) fn resolve_refs_in_value(value: &mut Value) {
    match value {
        Value::String(text) if text.contains("${env:") => *text = resolve_env_var(text),
        Value::Array(items) => items.iter_mut().for_each(resolve_refs_in_value),
        Value::Object(fields) => fields.values_mut().for_each(resolve_refs_in_value),
        _ => {}
    }
}

/// The wanted DTO with its own references resolved, for the comparison
/// before writing.
fn dto_with_refs_resolved<T>(dto: &T) -> Result<T, TuliproxError>
where
    T: Serialize + DeserializeOwned,
{
    let mut value = to_value(dto)?;
    resolve_refs_in_value(&mut value);
    serde_json::from_value(value)
        .map_err(|_| TuliproxError::Config("the wanted config could not be resolved for comparison".to_string()))
}

/// The value the plain text `text` loads as in YAML, with no resolving.
fn load_plain_scalar(text: &str) -> Option<Value> {
    let doc = format!("value: {text}\n");
    let mut loaded: Value = shared::utils::yaml_from_reader(doc.as_bytes()).ok()?;
    loaded.get_mut("value").map(Value::take)
}

/// Whether the built value is the expected one. A built text must equal
/// the expected text, so a value cut by a YAML comment is refused. A
/// built non-text also matches when the expected text loads as exactly
/// this value in YAML, as an unquoted reference in the file does for a
/// number, a boolean, null or a list.
fn values_match(built: &Value, expected: &Value) -> bool {
    if built == expected {
        return true;
    }
    if let Value::String(text) = expected {
        if !built.is_string() {
            return load_plain_scalar(text).as_ref() == Some(built);
        }
    }
    match (built, expected) {
        (Value::Object(built), Value::Object(expected)) => {
            built.len() == expected.len()
                && built.iter().all(|(key, value)| expected.get(key).is_some_and(|other| values_match(value, other)))
        }
        (Value::Array(built), Value::Array(expected)) => {
            built.len() == expected.len() && built.iter().zip(expected).all(|(value, other)| values_match(value, other))
        }
        _ => false,
    }
}

/// The first path where two prepared values differ, by key and index only.
fn diff_path(built: &Value, wanted: &Value, path: &str) -> Option<String> {
    if values_match(built, wanted) {
        return None;
    }
    match (built, wanted) {
        (Value::Object(built), Value::Object(wanted)) => {
            for (key, built_value) in built {
                let child = if path.is_empty() { key.clone() } else { format!("{path}.{key}") };
                match wanted.get(key) {
                    Some(wanted_value) => {
                        if let Some(found) = diff_path(built_value, wanted_value, &child) {
                            return Some(found);
                        }
                    }
                    None => return Some(child),
                }
            }
            for key in wanted.keys() {
                if !built.contains_key(key) {
                    return Some(if path.is_empty() { key.clone() } else { format!("{path}.{key}") });
                }
            }
            Some(path.to_string())
        }
        (Value::Array(built), Value::Array(wanted)) => {
            for (index, built_value) in built.iter().enumerate() {
                let child = format!("{path}[{index}]");
                match wanted.get(index) {
                    Some(wanted_value) => {
                        if let Some(found) = diff_path(built_value, wanted_value, &child) {
                            return Some(found);
                        }
                    }
                    None => return Some(child),
                }
            }
            if wanted.len() > built.len() {
                return Some(format!("{path}[{}]", built.len()));
            }
            Some(path.to_string())
        }
        _ => Some(path.to_string()),
    }
}

/// Resolves the built text, parses it as the DTO and compares it with the
/// wanted config with its own references resolved. A mismatch names the
/// file and the field path, never a value.
fn verify_text_matches_wanted<T>(
    text: &str,
    wanted: &T,
    file: &str,
    prepare: &(dyn Fn(&mut T) + Sync),
) -> Result<(), TuliproxError>
where
    T: Clone + Serialize + DeserializeOwned,
{
    let resolved_text = resolve_env_var(text);
    let parsed: T = shared::utils::yaml_from_reader(resolved_text.as_bytes()).map_err(|err| {
        TuliproxError::Config(format!("could not verify {file} before writing: {}", yaml_error_without_content(&err)))
    })?;
    let built = prepared_value(&parsed, prepare)?;
    let expected = prepared_value(&dto_with_refs_resolved(wanted)?, prepare)?;
    if !values_match(&built, &expected) {
        let path = diff_path(&built, &expected, "").filter(|path| !path.is_empty());
        let at = path.as_deref().unwrap_or("root");
        return Err(TuliproxError::Config(format!(
            "the config written to {file} does not match the wanted config at {at}; the file was not changed"
        )));
    }
    Ok(())
}

/// Saves the wanted config while keeping the `${env:VAR}` references of
/// unchanged values as written in the file. A missing file is written as
/// wanted; a file that exists but cannot be read or parsed is an error and
/// stays untouched. The built text is verified against the wanted config
/// before anything is written. Reading, parsing and verifying run on the
/// blocking pool; the caller holds the file lock across this call.
pub(crate) async fn save_preserving_env<T>(
    file_path: &str,
    backup_dir: &str,
    wanted: &T,
    default_name: &str,
    label: &str,
    prepare: Arc<dyn Fn(&mut T) + Sync + Send>,
) -> Result<(), TuliproxError>
where
    T: Clone + Serialize + DeserializeOwned + Send + Sync + 'static,
{
    let wanted_json = to_value(wanted)?;
    if contains_reserved_text(&wanted_json) {
        return Err(TuliproxError::Config(format!("the wanted config for {file_path} holds a reserved text")));
    }
    let file_path = file_path.to_string();
    let read_path = file_path.clone();
    let label = label.to_string();
    let wanted = wanted.clone();
    let text = tokio::task::spawn_blocking(move || {
        let file_path = read_path.as_str();
        let label = label.as_str();
        let mut config = wanted_json;
        if let Some((raw, resolved)) = read_raw_and_resolved::<T>(file_path, label, true)? {
            let resolved_prepared = prepared_value(&resolved, &*prepare)?;
            let wanted_prepared = prepared_value(&wanted, &*prepare)?;
            keep_env_references_inner(
                &mut config,
                &raw,
                Some(&resolved_prepared),
                Some(&wanted_prepared),
                &[],
                &mut Vec::new(),
                ENV_RENAMES,
            );
        }
        mark_remaining_user_refs(&mut config);
        // A reference whose style fits no YAML form only fails the save when it
        // stays in the written config. Changed or deleted fields never reach it.
        if has_unmarkable_env_scalar(&config) {
            return Err(TuliproxError::Config(format!(
                "a value with an environment variable in {file_path} can't be written back unchanged, \
                 use a variable without both kinds of quotes"
            )));
        }
        let mut scalars = Vec::new();
        take_env_scalars(&mut config, &mut scalars);
        let text = crate::config_to_yaml(&config)?;
        let text = replace_env_scalars(&text, &scalars);
        verify_text_matches_wanted(&text, &wanted, file_path, &*prepare)?;
        Ok(text)
    })
    .await
    .map_err(|err| TuliproxError::Config(format!("could not save {file_path}: {err}")))??;
    crate::write_config_text_file(&file_path, backup_dir, &text, default_name, None).await?;
    Ok(())
}

#[cfg(test)]
mod tests;
