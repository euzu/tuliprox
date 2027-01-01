use super::{encode_m3u_catchup_token, M3uCatchupToken};
use chrono::{DateTime, NaiveDateTime, Utc};
use shared::{
    error::TuliproxError,
    model::CatchupProperties,
    utils::{short_hash, Internable},
};
use std::{borrow::Cow, sync::Arc};
use url::Url;

pub const M3U_CATCHUP_ROUTE_PREFIX: &str = "m3u-catchup";
pub const M3U_CATCHUP_MARKER: &str = "tuliprox-catchup";
const COLLECTOR_PREFIX: &str = "v";
const M3U_APPEND_TEMPLATE: &str = "?utc={utc}&lutc={lutc}";
/// Default when source declares append (`catchup=` / `catchup-type=`) without `catchup-source`.
/// Matches the usual Wink/Zabava query shape; an explicit `catchup-source` always wins.
const M3U_APPEND_MODE_DEFAULT_TEMPLATE: &str = "?offset=-${offset}&utcstart=${timestamp}";
const M3U_CATCHUP_PARAM_UTC: &str = "utc";
const M3U_CATCHUP_PARAM_LUTC: &str = "lutc";
const XC_START_TEMPLATE: &str = "{Y}-{m}-{d}:{H}-{M}-{S}";
const FLUSSONIC_UTC_SENTINEL: &str = "__TULIPROX_M3U_CATCHUP_UTC__";
const XTREAM_BRIDGE_START_FORMATS: [&str; 4] = ["%Y-%m-%d %H:%M", "%Y-%m-%d:%H-%M", "%Y-%m-%d:%H:%M", "%Y-%m-%d-%H-%M"];
const MAX_CATCHUP_FUTURE_SKEW_SECS: i64 = 10 * 60;
const MAX_FLUSSONIC_ARCHIVE_DURATION_SECS: i64 = 7 * 24 * 60 * 60;

fn has_flussonic_hls_source_override(catchup: &CatchupProperties) -> bool {
    catchup.native_flussonic_player_mode() == Some("flussonic")
        && catchup.source.as_deref().is_some_and(|source| !source.trim().is_empty())
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct M3uCatchupRewrite {
    pub mode: Arc<str>,
    pub source: Arc<str>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedM3uCatchup {
    pub url: String,
    pub discriminator: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum TemplateSegment {
    Literal(String),
    Placeholder(String),
}

fn mode_alias(mode: &str) -> &str {
    if mode.eq_ignore_ascii_case("append") {
        "append"
    } else if mode.eq_ignore_ascii_case("default") {
        "default"
    } else if mode.eq_ignore_ascii_case("shift") {
        "shift"
    } else if mode.eq_ignore_ascii_case("xc") {
        "xc"
    } else if ["fs", "flussonic", "flussonic-hls", "flussonic-ts"].iter().any(|alias| mode.eq_ignore_ascii_case(alias))
    {
        "fs"
    } else if mode.eq_ignore_ascii_case("vod") {
        "vod"
    } else {
        mode
    }
}

fn parse_template(template: &str) -> Vec<TemplateSegment> {
    let mut segments = Vec::new();
    let mut current = String::new();
    let bytes = template.as_bytes();
    let mut idx = 0usize;

    while idx < bytes.len() {
        let start = if bytes[idx] == b'{' {
            Some((idx, 1usize))
        } else if idx + 1 < bytes.len() && bytes[idx] == b'$' && bytes[idx + 1] == b'{' {
            Some((idx, 2usize))
        } else {
            None
        };

        let Some((placeholder_start, open_len)) = start else {
            // Push the full char; pushing single bytes as chars corrupts multi-byte UTF-8
            let ch_len = template[idx..].chars().next().map_or(1, char::len_utf8);
            current.push_str(&template[idx..idx + ch_len]);
            idx += ch_len;
            continue;
        };

        if !current.is_empty() {
            segments.push(TemplateSegment::Literal(std::mem::take(&mut current)));
        }

        let mut end = placeholder_start + open_len;
        while end < bytes.len() && bytes[end] != b'}' {
            end += 1;
        }
        if end >= bytes.len() {
            current.push_str(&template[placeholder_start..]);
            break;
        }

        segments.push(TemplateSegment::Placeholder(template[placeholder_start..=end].to_string()));
        idx = end + 1;
    }

    if !current.is_empty() {
        segments.push(TemplateSegment::Literal(current));
    }

    segments
}

fn collect_placeholders(segments: &[TemplateSegment]) -> Vec<&str> {
    segments
        .iter()
        .filter_map(|segment| match segment {
            TemplateSegment::Placeholder(value) => Some(value.as_str()),
            TemplateSegment::Literal(_) => None,
        })
        .collect()
}

fn build_local_source(base_url: &str, path: &str, token: &str, placeholders: &[&str], append_mode: bool) -> String {
    let mut source = if append_mode {
        format!("?{M3U_CATCHUP_MARKER}={token}")
    } else {
        format!("{base_url}/{M3U_CATCHUP_ROUTE_PREFIX}/{token}")
    };
    if !append_mode && !path.is_empty() {
        source.push('/');
        source.push_str(path.trim_start_matches('/'));
    }

    for (idx, placeholder) in placeholders.iter().enumerate() {
        let separator = if idx == 0 && !source.contains('?') { '?' } else { '&' };
        source.push(separator);
        source.push_str(COLLECTOR_PREFIX);
        source.push_str(&idx.to_string());
        source.push('=');
        source.push_str(placeholder);
    }

    source
}

fn append_siptv_template(source_url: &str) -> String {
    if source_url.contains('?') {
        format!("&{}", M3U_APPEND_TEMPLATE.trim_start_matches('?'))
    } else {
        M3U_APPEND_TEMPLATE.to_string()
    }
}

fn append_mode_default_template(source_url: &str) -> String {
    append_query_template(source_url, M3U_APPEND_MODE_DEFAULT_TEMPLATE).unwrap_or_else(|| {
        if source_url.contains('?') {
            format!("{source_url}&{}", M3U_APPEND_MODE_DEFAULT_TEMPLATE.trim_start_matches('?'))
        } else {
            format!("{source_url}{M3U_APPEND_MODE_DEFAULT_TEMPLATE}")
        }
    })
}

fn derive_xc_template(source_url: &str) -> Option<String> {
    let parsed = Url::parse(source_url).ok()?;
    let mut segments = parsed.path_segments().map(|it| it.map(ToString::to_string).collect::<Vec<_>>())?;
    if segments.len() < 3 {
        return None;
    }

    let file_name = segments.pop()?;
    let password = segments.pop()?;
    let username = segments.pop()?;
    if segments.last().is_some_and(|last| last == "live") {
        let _ = segments.pop();
    }
    segments.push("timeshift".to_string());
    segments.push(username);
    segments.push(password);
    segments.push("{duration:60}".to_string());
    segments.push(XC_START_TEMPLATE.to_string());
    segments.push(file_name);

    let mut rebuilt = parsed;
    let new_path = format!("/{}", segments.join("/"));
    rebuilt.set_path(&new_path);
    Some(rebuilt.into())
}

/// Derives the bounded Flussonic archive template for a live stream URL.
///
/// Returns `{prefix}archive-{utc}-{duration}.m3u8{suffix}` when the live URL path
/// ends with `/mono.m3u8` preceded by a non-empty channel segment, keeping any query
/// string and fragment byte-exact without re-encoding.
pub fn flussonic_bounded_archive_template(live_url: &str) -> Option<String> {
    let url = Url::parse(live_url).ok()?;
    let channel_path = url.path().strip_suffix("/mono.m3u8")?;
    if channel_path.rsplit('/').next().is_none_or(str::is_empty) {
        return None;
    }

    // Replace only the filename so signed queries and the original live URL remain byte-for-byte intact.
    let suffix_start = live_url.find(['?', '#']).unwrap_or(live_url.len());
    let prefix = live_url[..suffix_start].strip_suffix("mono.m3u8")?;
    Some(format!("{prefix}archive-{{utc}}-{{duration}}.m3u8{}", &live_url[suffix_start..]))
}

fn derive_flussonic_template(source_url: &str) -> Option<String> {
    let mut parsed = Url::parse(source_url).ok()?;
    let mut segments = parsed.path_segments().map(|it| it.map(ToString::to_string).collect::<Vec<_>>())?;
    let file_name = segments.pop()?;
    segments.push(format!("timeshift_abs-{FLUSSONIC_UTC_SENTINEL}{}", extract_suffix_from_filename(&file_name)));
    parsed.set_path(&format!("/{}", segments.join("/")));
    Some(String::from(parsed).replace(FLUSSONIC_UTC_SENTINEL, "{utc}"))
}

fn append_query_template(source_url: &str, source_template: &str) -> Option<String> {
    let mut parsed = Url::parse(source_url).ok()?;
    let append = source_template.strip_prefix('?').unwrap_or(source_template);
    let mut merged = parsed.query().map(ToString::to_string).unwrap_or_default();
    if !merged.is_empty() && !append.is_empty() {
        merged.push('&');
    }
    merged.push_str(append);
    parsed.set_query((!merged.is_empty()).then_some(merged.as_str()));
    Some(parsed.into())
}

fn extract_suffix_from_filename(file_name: &str) -> &str {
    file_name.char_indices().find_map(|(idx, ch)| (ch == '.').then_some(&file_name[idx..])).unwrap_or_default()
}

fn is_append_like_query_source(mode: &str, source: &str) -> bool {
    mode_alias(mode) == "append" || source.starts_with('?')
}

/// Build `archive|{utc}|{duration}` when the resolved provider URL still carries append/shift
/// query markers. Session tokens keep this discriminator so the panel can show Catchup/EPG
/// after HLS rewrite drops `utc`/`utcstart` from segment URLs.
pub fn parse_catchup_timestamp(value: &str) -> Option<i64> {
    if value.len() == 14 && value.bytes().all(|byte| byte.is_ascii_digit()) {
        return NaiveDateTime::parse_from_str(value, "%Y%m%d%H%M%S").ok().map(|dt| dt.and_utc().timestamp());
    }
    let timestamp = value.parse::<i64>().ok()?;
    DateTime::from_timestamp(timestamp, 0).map(|_| timestamp)
}

/// Extract catch-up start timestamp from raw query parameters (such as `utc`, `utcstart`, `v0`, or `timestamp`).
pub fn extract_m3u_catchup_start_ts(raw_query: Option<&str>) -> Option<i64> {
    let query = raw_query?;
    for (key, val) in url::form_urlencoded::parse(query.as_bytes()) {
        if key.eq_ignore_ascii_case("utc")
            || key.eq_ignore_ascii_case("utcstart")
            || key.eq_ignore_ascii_case("timestamp")
            || key.eq_ignore_ascii_case("v0")
        {
            if let Some(ts) = parse_catchup_timestamp(&val) {
                return Some(ts);
            }
        }
    }
    None
}

/// Resolve the catch-up start the template renders for this request.
///
/// Collectors are resolved with the same rules as
/// [`resolve_m3u_catchup_url`] (named params first, then indexed `v0`/`v1`
/// slots), so the returned timestamp is the start in the provider URL even
/// when the first collector carries an offset or duration instead.
pub fn resolve_m3u_catchup_start_ts(
    source_url: &str,
    catchup: &CatchupProperties,
    raw_query: Option<&str>,
) -> Option<i64> {
    let template = derived_template_for_mode(source_url, catchup)?;
    let segments = parse_template(template.as_ref());
    let placeholders = collect_placeholders(&segments);
    let collectors = resolve_collectors(raw_query, &placeholders);
    placeholders.iter().enumerate().find_map(|(idx, placeholder)| {
        let name = placeholder_name(placeholder);
        if !["utc", "timestamp", "utcstart"].iter().any(|start| name.eq_ignore_ascii_case(start)) {
            return None;
        }
        let (_, value) = collectors.iter().find(|(collector_idx, _)| *collector_idx == idx)?;
        parse_catchup_timestamp(value)
    })
}

fn validate_catchup_start(start: i64) -> Result<(), TuliproxError> {
    if start > Utc::now().timestamp().saturating_add(MAX_CATCHUP_FUTURE_SKEW_SECS) {
        return Err(TuliproxError::RepositoryM3u("Catchup start timestamp is in the future".to_string()));
    }
    Ok(())
}

fn archive_discriminator_from_resolved_url(url: &str) -> Result<Option<String>, TuliproxError> {
    let Ok(parsed) = Url::parse(url) else {
        return Ok(None);
    };
    let mut start_ts = None;
    let mut end_ts = None;
    let mut duration_value = None;
    for (key, value) in parsed.query_pairs() {
        if key.eq_ignore_ascii_case("utc")
            || key.eq_ignore_ascii_case("utcstart")
            || key.eq_ignore_ascii_case("timestamp")
        {
            start_ts =
                Some(parse_catchup_timestamp(&value).ok_or_else(|| {
                    TuliproxError::RepositoryM3u(format!("Invalid catchup start timestamp: {value}"))
                })?);
        } else if key.eq_ignore_ascii_case("lutc") {
            end_ts = Some(
                parse_catchup_timestamp(&value)
                    .ok_or_else(|| TuliproxError::RepositoryM3u(format!("Invalid catchup end timestamp: {value}")))?,
            );
        } else if key.eq_ignore_ascii_case("offset") || key.eq_ignore_ascii_case("duration") {
            duration_value = Some(value.into_owned());
        }
    }
    let Some(start) = start_ts else {
        if end_ts.is_some() {
            return Err(TuliproxError::RepositoryM3u("Catchup window is missing a start timestamp".to_string()));
        }
        return Ok(None);
    };
    validate_catchup_start(start)?;
    let duration_secs = duration_value
        .map(|value| {
            let duration = value
                .parse::<i64>()
                .ok()
                .and_then(i64::checked_abs)
                .ok_or_else(|| TuliproxError::RepositoryM3u(format!("Invalid catchup duration: {value}")))?;
            if duration == 0 {
                return Err(TuliproxError::RepositoryM3u("Catchup duration must be greater than zero".to_string()));
            }
            Ok(duration)
        })
        .transpose()?;
    let duration = if let Some(end) = end_ts {
        end.checked_sub(start)
            .filter(|duration| *duration > 0)
            .ok_or_else(|| TuliproxError::RepositoryM3u("Catchup end must be after its start".to_string()))?
    } else {
        duration_secs.unwrap_or(0)
    };
    Ok(Some(format!("archive|{start}|{duration}")))
}

fn derived_template_for_mode<'a>(source_url: &'a str, catchup: &'a CatchupProperties) -> Option<Cow<'a, str>> {
    let mode = catchup.effective_mode().unwrap_or_default();
    if let Some(source) = catchup.source.as_deref().filter(|source| !source.is_empty()) {
        return Some(if is_append_like_query_source(mode, source) {
            append_query_template(source_url, source).map(Cow::Owned)?
        } else {
            Cow::Borrowed(source)
        });
    }

    match mode_alias(mode) {
        "shift" => Some(Cow::Owned(format!("{source_url}{}", append_siptv_template(source_url)))),
        // Append without catchup-source: Wink-style offset/utcstart template.
        // Explicit catchup-source is handled above and always wins.
        "append" => Some(Cow::Owned(append_mode_default_template(source_url))),
        "xc" => derive_xc_template(source_url).map(Cow::Owned),
        "fs" => derive_flussonic_template(source_url).map(Cow::Owned),
        "vod" => Some(Cow::Borrowed("{catchup-id}")),
        _ => None,
    }
}

fn resolve_collectors(raw_query: Option<&str>, placeholders: &[&str]) -> Vec<(usize, String)> {
    let mut collectors: Vec<Option<String>> = vec![None; placeholders.len()];
    let Some(raw_query) = raw_query else {
        return into_collectors(collectors);
    };

    let params: Vec<(String, String)> = url::form_urlencoded::parse(raw_query.as_bytes())
        .filter(|(key, _)| !key.eq_ignore_ascii_case(M3U_CATCHUP_MARKER))
        .map(|(k, v)| (k.into_owned(), v.into_owned()))
        .collect();

    // First pass: named mapping for native SIPTV-style placeholders.
    // Smart IPTV strips the proxy marker and indexed `v0`/`v1` keys, leaving
    // only `utc`/`lutc` in the request. Map those by placeholder name so the
    // upstream URL still gets the correct values.
    for (collector, placeholder) in collectors.iter_mut().zip(placeholders) {
        let name = placeholder_name(placeholder);
        if let Some((_, value)) = params.iter().find(|(key, _)| query_key_matches_placeholder(key, name)) {
            *collector = Some(value.clone());
        }
    }

    // Second pass: indexed mapping for proxy-rewritten requests carrying
    // `v0`/`v1` collectors, falling back only where the named pass did not
    // already fill the slot (so callers can mix both styles in one query).
    for (key, value) in &params {
        let Some(idx) = key.strip_prefix(COLLECTOR_PREFIX).and_then(|suffix| suffix.parse::<usize>().ok()) else {
            continue;
        };
        if let Some(collector) = collectors.get_mut(idx).filter(|collector| collector.is_none()) {
            *collector = Some(value.clone());
        }
    }

    fill_collectors_from_utc_lutc(&mut collectors, placeholders, &params);

    into_collectors(collectors)
}

fn query_key_matches_placeholder(key: &str, placeholder: &str) -> bool {
    if key.eq_ignore_ascii_case(placeholder) {
        return true;
    }
    if ["timestamp", "utcstart", "utc"].iter().any(|name| placeholder.eq_ignore_ascii_case(name)) {
        return key.eq_ignore_ascii_case("timestamp")
            || key.eq_ignore_ascii_case("utcstart")
            || key.eq_ignore_ascii_case(M3U_CATCHUP_PARAM_UTC);
    }
    false
}

fn fill_collectors_from_utc_lutc(
    collectors: &mut [Option<String>],
    placeholders: &[&str],
    params: &[(String, String)],
) {
    let utc =
        params.iter().find(|(key, _)| key.eq_ignore_ascii_case(M3U_CATCHUP_PARAM_UTC)).map(|(_, value)| value.as_str());
    let duration = utc
        .and_then(parse_catchup_timestamp)
        .zip(
            params
                .iter()
                .find(|(key, _)| key.eq_ignore_ascii_case(M3U_CATCHUP_PARAM_LUTC))
                .and_then(|(_, value)| parse_catchup_timestamp(value)),
        )
        .and_then(|(start, end)| end.checked_sub(start).filter(|duration| *duration > 0))
        .map(|duration| duration.to_string());

    for (collector, placeholder) in collectors.iter_mut().zip(placeholders) {
        if collector.is_some() {
            continue;
        }
        let name = placeholder_name(placeholder);
        if ["timestamp", "utcstart", "utc"].iter().any(|candidate| name.eq_ignore_ascii_case(candidate)) {
            if let Some(value) = utc {
                *collector = Some(value.to_string());
            }
        } else if ["offset", "duration"].iter().any(|candidate| name.eq_ignore_ascii_case(candidate)) {
            if let Some(value) = duration.as_ref() {
                *collector = Some(value.clone());
            }
        }
    }
}

fn into_collectors(collectors: Vec<Option<String>>) -> Vec<(usize, String)> {
    collectors.into_iter().enumerate().filter_map(|(idx, val)| val.map(|v| (idx, v))).collect()
}

fn placeholder_name(placeholder: &str) -> &str {
    let trimmed = placeholder.strip_prefix("${").unwrap_or(placeholder);
    let trimmed = trimmed.strip_prefix('{').unwrap_or(trimmed);
    trimmed.strip_suffix('}').unwrap_or(trimmed)
}

fn render_template(segments: &[TemplateSegment], collectors: &[(usize, String)]) -> Result<String, TuliproxError> {
    let mut collector_idx = 0usize;
    let mut output = String::new();

    for segment in segments {
        match segment {
            TemplateSegment::Literal(literal) => output.push_str(literal),
            TemplateSegment::Placeholder(placeholder) => {
                let Some((actual_idx, value)) = collectors.get(collector_idx) else {
                    return Err(TuliproxError::Crypto("Missing catchup collector value".to_string()));
                };
                if *actual_idx != collector_idx {
                    return Err(TuliproxError::Crypto("Catchup collector sequence is sparse".to_string()));
                }
                let strips_sign =
                    ["offset", "duration"].iter().any(|name| placeholder_name(placeholder).eq_ignore_ascii_case(name));
                let value = if strips_sign && output.ends_with('-') {
                    value.strip_prefix('-').unwrap_or(value)
                } else if strips_sign && output.ends_with('+') {
                    value.strip_prefix('+').unwrap_or(value)
                } else {
                    value
                };
                output.push_str(value);
                collector_idx += 1;
            }
        }
    }

    if collector_idx != collectors.len() {
        return Err(TuliproxError::Crypto("Unexpected extra catchup collector values".to_string()));
    }

    Ok(output)
}

#[allow(clippy::too_many_arguments)]
pub fn build_m3u_catchup_rewrite(
    secret: &[u8; 16],
    base_url: &str,
    username: &str,
    password: &str,
    target_id: u16,
    virtual_id: u32,
    source_url: &str,
    catchup: &CatchupProperties,
) -> Result<Option<M3uCatchupRewrite>, TuliproxError> {
    if catchup.native_flussonic_player_mode().is_some() && !has_flussonic_hls_source_override(catchup) {
        return Ok(None);
    }
    let Some(template) = derived_template_for_mode(source_url, catchup) else {
        return Ok(None);
    };
    let token =
        encode_m3u_catchup_token(secret, &M3uCatchupToken::new(secret, username, password, target_id, virtual_id))?;
    let segments = parse_template(template.as_ref());
    let placeholders = collect_placeholders(&segments);
    let append_mode = catchup
        .source
        .as_deref()
        .filter(|source| !source.is_empty())
        .is_some_and(|source| is_append_like_query_source(catchup.effective_mode().unwrap_or_default(), source));

    let source = build_local_source(base_url, "", &token, &placeholders, append_mode);
    let mode = if append_mode { "append" } else { "default" };
    Ok(Some(M3uCatchupRewrite { mode: mode.intern(), source: source.intern() }))
}

pub fn has_m3u_catchup_marker(raw_query: Option<&str>) -> bool {
    raw_query.is_some_and(|query| {
        let mut explicit = false;
        let mut wink_start = false;
        let mut wink_window = false;
        for (key, _) in url::form_urlencoded::parse(query.as_bytes()) {
            explicit |= key.eq_ignore_ascii_case(M3U_CATCHUP_MARKER)
                || key.eq_ignore_ascii_case(M3U_CATCHUP_PARAM_UTC)
                || key.eq_ignore_ascii_case(M3U_CATCHUP_PARAM_LUTC);
            wink_start |= key.eq_ignore_ascii_case("utcstart");
            wink_window |= key.eq_ignore_ascii_case("offset") || key.eq_ignore_ascii_case("duration");
        }
        explicit || (wink_start && wink_window)
    })
}

pub fn is_xtream_m3u_catchup_supported(source_url: &str, catchup: &CatchupProperties) -> bool {
    xtream_m3u_catchup_segments(source_url, catchup).is_some()
}

fn xtream_m3u_catchup_segments(source_url: &str, catchup: &CatchupProperties) -> Option<Vec<TemplateSegment>> {
    let template = derived_template_for_mode(source_url, catchup)?;
    let segments = parse_template(template.as_ref());
    let mut has_placeholder = false;
    for segment in &segments {
        if let TemplateSegment::Placeholder(value) = segment {
            has_placeholder = true;
            if !matches!(value.as_str(), "{utc}" | "{duration}") {
                return None;
            }
        }
    }
    has_placeholder.then_some(segments)
}

pub fn parse_xtream_start_minute(start: &str) -> Option<NaiveDateTime> {
    XTREAM_BRIDGE_START_FORMATS.iter().find_map(|fmt| NaiveDateTime::parse_from_str(start, fmt).ok())
}

pub fn parse_xtream_bridge_start(start: &str) -> Result<i64, TuliproxError> {
    if let Ok(ts) = start.parse::<i64>() {
        return DateTime::from_timestamp(ts, 0)
            .map(|_| ts)
            .ok_or_else(|| TuliproxError::RepositoryM3u(format!("Invalid Xtream start timestamp: {start}")));
    }
    if let Some(dt) = parse_xtream_start_minute(start) {
        return Ok(dt.and_utc().timestamp());
    }
    Err(TuliproxError::RepositoryM3u(format!("Unsupported Xtream start time format: {start}")))
}

pub fn resolve_xtream_m3u_catchup_url(
    source_url: &str,
    catchup: &CatchupProperties,
    start: &str,
    duration_minutes: &str,
) -> Result<ResolvedM3uCatchup, TuliproxError> {
    let segments = xtream_m3u_catchup_segments(source_url, catchup).ok_or_else(|| {
        TuliproxError::RepositoryM3u("M3U catch-up template is not supported by the Xtream bridge".to_string())
    })?;
    let utc_start = parse_xtream_bridge_start(start)?;
    let minutes: u64 = duration_minutes
        .parse()
        .map_err(|_| TuliproxError::RepositoryM3u(format!("Invalid Xtream duration minutes: {duration_minutes}")))?;
    if minutes == 0 {
        return Err(TuliproxError::RepositoryM3u("Xtream duration must be greater than zero".to_string()));
    }
    let duration_secs = minutes
        .checked_mul(60)
        .ok_or_else(|| TuliproxError::RepositoryM3u("Xtream duration minutes overflow seconds".to_string()))?;
    let duration_i64 = i64::try_from(duration_secs)
        .map_err(|_| TuliproxError::RepositoryM3u("Xtream duration exceeds the supported range".to_string()))?;
    validate_catchup_start(utc_start)?;
    utc_start
        .checked_add(duration_i64)
        .ok_or_else(|| TuliproxError::RepositoryM3u("Xtream catchup end timestamp overflow".to_string()))?;

    let mut collectors: Vec<(usize, String)> = segments
        .iter()
        .filter_map(|segment| match segment {
            TemplateSegment::Placeholder(value) => Some(value.as_str()),
            TemplateSegment::Literal(_) => None,
        })
        .enumerate()
        .map(|(idx, p)| {
            let value = if p == "{utc}" { utc_start.to_string() } else { duration_secs.to_string() };
            (idx, value)
        })
        .collect();

    let bounded_discriminator =
        if has_flussonic_hls_source_override(catchup) && catchup.flussonic_archive_max_duration_secs.is_some() {
            validate_flussonic_archive_collectors(
                &collect_placeholders(&segments),
                &mut collectors,
                None,
                catchup.flussonic_archive_max_duration_secs,
            )?
        } else {
            None
        };
    let url = render_template(&segments, &collectors)?;
    let discriminator = bounded_discriminator.unwrap_or_else(|| short_hash(&url));
    Ok(ResolvedM3uCatchup { url, discriminator })
}

fn validate_flussonic_archive_collectors(
    placeholders: &[&str],
    collectors: &mut [(usize, String)],
    raw_query: Option<&str>,
    max_duration_secs: Option<u32>,
) -> Result<Option<String>, TuliproxError> {
    let Some(start_idx) = placeholders.iter().position(|p| placeholder_name(p) == "utc") else {
        return Ok(None);
    };
    let Some(duration_idx) = placeholders.iter().position(|p| placeholder_name(p) == "duration") else {
        return Ok(None);
    };
    let invalid_window = || TuliproxError::RepositoryM3u("Invalid bounded Flussonic archive range".to_string());
    let start =
        parse_catchup_timestamp(&collectors[start_idx].1).filter(|start| *start >= 0).ok_or_else(invalid_window)?;
    validate_catchup_start(start)?;
    let mut duration = collectors[duration_idx].1.parse::<i64>().map_err(|_| invalid_window())?;
    if let Some(query) = raw_query {
        let params: Vec<_> = url::form_urlencoded::parse(query.as_bytes()).collect();
        let utc = params.iter().find(|(key, _)| key.eq_ignore_ascii_case("utc"));
        let lutc = params.iter().find(|(key, _)| key.eq_ignore_ascii_case("lutc"));
        if utc.is_some() || lutc.is_some() {
            let end = lutc.and_then(|(_, value)| parse_catchup_timestamp(value)).ok_or_else(invalid_window)?;
            if utc.and_then(|(_, value)| parse_catchup_timestamp(value)) != Some(start) {
                return Err(invalid_window());
            }
            duration = end.checked_sub(start).ok_or_else(invalid_window)?;
        }
    }
    // Validate the requested range before capping so malformed and reversed ranges cannot become valid.
    if duration <= 0 {
        return Err(invalid_window());
    }
    start.checked_add(duration).and_then(|end| DateTime::from_timestamp(end, 0)).ok_or_else(invalid_window)?;
    if let Some(window) = max_duration_secs {
        if !(1..=MAX_FLUSSONIC_ARCHIVE_DURATION_SECS).contains(&i64::from(window)) {
            return Err(invalid_window());
        }
        duration = duration.min(i64::from(window));
    }
    if !(1..=MAX_FLUSSONIC_ARCHIVE_DURATION_SECS).contains(&duration) {
        return Err(TuliproxError::RepositoryM3u(
            "Flussonic archive duration must be between 1 second and 7 days".to_string(),
        ));
    }
    // All repeated placeholders use the same validated range, including indexed player requests.
    for ((_, value), placeholder) in collectors.iter_mut().zip(placeholders) {
        match placeholder_name(placeholder) {
            "utc" => *value = start.to_string(),
            "duration" => *value = duration.to_string(),
            _ => {}
        }
    }
    Ok(Some(format!("archive|{start}|{duration}")))
}

pub fn resolve_m3u_catchup_url(
    source_url: &str,
    catchup: &CatchupProperties,
    raw_query: Option<&str>,
) -> Result<Option<ResolvedM3uCatchup>, TuliproxError> {
    let Some(template) = derived_template_for_mode(source_url, catchup) else {
        return Ok(None);
    };
    let segments = parse_template(template.as_ref());
    let placeholders = collect_placeholders(&segments);
    let mut collectors = resolve_collectors(raw_query, &placeholders);
    if collectors.len() != placeholders.len() {
        return Err(TuliproxError::Crypto(format!(
            "Catchup collector mismatch: expected {}, got {}",
            placeholders.len(),
            collectors.len()
        )));
    }

    let bounded_discriminator = if has_flussonic_hls_source_override(catchup) {
        validate_flussonic_archive_collectors(
            &placeholders,
            &mut collectors,
            raw_query,
            catchup.flussonic_archive_max_duration_secs,
        )?
    } else {
        None
    };
    let url = render_template(&segments, &collectors)?;
    // Prefer archive|{utc}|{duration} so Streams/History can recover EPG from the session token
    // after append/shift query params are stripped from rewritten HLS segment URLs.
    let discriminator = bounded_discriminator.or(archive_discriminator_from_resolved_url(&url)?).unwrap_or_else(|| {
        let mut discriminator = url::form_urlencoded::Serializer::new(String::new());
        let mode = catchup.effective_mode().unwrap_or_default();
        discriminator.append_pair("mode", if mode.is_empty() { "default" } else { mode });
        for (idx, value) in &collectors {
            discriminator.append_pair(&format!("{COLLECTOR_PREFIX}{idx}"), value);
        }
        short_hash(&discriminator.finish())
    });
    Ok(Some(ResolvedM3uCatchup { url, discriminator }))
}

#[cfg(test)]
mod tests {
    use super::{
        build_m3u_catchup_rewrite, flussonic_bounded_archive_template, has_m3u_catchup_marker,
        is_xtream_m3u_catchup_supported, parse_template, render_template, resolve_m3u_catchup_url,
        resolve_xtream_m3u_catchup_url, M3U_CATCHUP_MARKER,
    };
    use shared::{error::TuliproxError, model::CatchupProperties, utils::Internable};

    fn bounded_flussonic_properties() -> CatchupProperties {
        CatchupProperties {
            mode: Some("fs".intern()),
            catchup_type: Some("flussonic".intern()),
            source: Some(
                "https://provider.example/channel/archive-{utc}-{duration}.m3u8?token=a%2Fb&auth=secret".intern(),
            ),
            ..CatchupProperties::default()
        }
    }

    #[test]
    fn flussonic_explicit_hls_source_is_exported() -> Result<(), TuliproxError> {
        let mut catchup = bounded_flussonic_properties();
        let rewrite = build_m3u_catchup_rewrite(
            &[7; 16],
            "http://proxy.example",
            "alice",
            "pw",
            7,
            42,
            "https://provider.example/channel/mono.m3u8?token=secret",
            &catchup,
        )?
        .ok_or_else(|| TuliproxError::RepositoryM3u("Missing rewrite".to_string()))?;
        assert_eq!(rewrite.mode.as_ref(), "default");
        assert!(rewrite.source.contains("v0={utc}&v1={duration}"));
        assert!(!rewrite.source.contains("secret"));
        catchup.source = None;
        assert!(build_m3u_catchup_rewrite(
            &[7; 16],
            "http://proxy.example",
            "alice",
            "pw",
            7,
            42,
            "https://provider.example/channel/mono.m3u8",
            &catchup
        )?
        .is_none());
        catchup = bounded_flussonic_properties();
        catchup.catchup_type = Some("flussonic-ts".intern());
        assert!(build_m3u_catchup_rewrite(
            &[7; 16],
            "http://proxy.example",
            "alice",
            "pw",
            7,
            42,
            "https://provider.example/channel/mpegts",
            &catchup
        )?
        .is_none());
        Ok(())
    }

    #[test]
    fn flussonic_bounded_source_uses_validated_window_and_distinct_identity() -> Result<(), TuliproxError> {
        let catchup = bounded_flussonic_properties();
        let first = resolve_m3u_catchup_url(
            "https://provider.example/channel/mono.m3u8",
            &catchup,
            Some("utc=1717200000&lutc=1717203600&duration=99999999"),
        )?
        .ok_or_else(|| TuliproxError::RepositoryM3u("Missing resolution".to_string()))?;
        assert_eq!(first.url, "https://provider.example/channel/archive-1717200000-3600.m3u8?token=a%2Fb&auth=secret");
        assert_eq!(first.discriminator, "archive|1717200000|3600");
        let indexed = resolve_m3u_catchup_url(
            "https://provider.example/channel/mono.m3u8",
            &catchup,
            Some("v0=1717200000&v1=3600"),
        )?;
        assert_eq!(indexed, Some(first.clone()));
        let second = resolve_m3u_catchup_url(
            "https://provider.example/channel/mono.m3u8",
            &catchup,
            Some("utc=1717200000&lutc=1717207200"),
        )?
        .ok_or_else(|| TuliproxError::RepositoryM3u("Missing resolution".to_string()))?;
        assert_ne!(first.discriminator, second.discriminator);
        assert_ne!(first.url, second.url);
        Ok(())
    }

    #[test]
    fn flussonic_bounded_source_rejects_invalid_or_excessive_windows() {
        let catchup = bounded_flussonic_properties();
        for query in [
            "utc=1717200000",
            "lutc=1717203600",
            "utc=invalid&lutc=1717203600",
            "utc=1717200000&lutc=invalid",
            "utc=1717200000&lutc=1717200000",
            "utc=1717203600&lutc=1717200000",
            "utc=1717200000&lutc=1717804801",
            "utc=1717200000&duration=3600",
            "v0=1717200000&v1=0",
            "v0=1717200000&v1=-3600",
            "v0=1717200000&v1=604801",
            "v0=-1&v1=3600",
            "v0=999999999999999999&v1=3600",
        ] {
            assert!(
                resolve_m3u_catchup_url("https://provider.example/channel/mono.m3u8", &catchup, Some(query)).is_err(),
                "{query}"
            );
        }
    }

    #[test]
    fn generated_flussonic_window_caps_long_ranges_and_session_identity() -> Result<(), TuliproxError> {
        let live_url = "https://provider.example/channel/mono.m3u8";
        let mut catchup = bounded_flussonic_properties();
        catchup.flussonic_archive_max_duration_secs = Some(14400);
        let start = chrono::Utc::now().timestamp() - 10 * 24 * 60 * 60;
        let end = start + 10 * 24 * 60 * 60;
        let expected = resolve_m3u_catchup_url(live_url, &catchup, Some(&format!("v0={start}&v1=14400")))?;
        for query in [
            format!("utc={start}&lutc={end}"),
            format!("utc={start}&lutc={}&duration=99999999", start + 265_000),
            format!("v0={start}&v1=864000"),
        ] {
            let resolved = resolve_m3u_catchup_url(live_url, &catchup, Some(&query))?;
            assert_eq!(resolved, expected);
        }
        let resolved = expected.ok_or_else(|| TuliproxError::RepositoryM3u("Missing resolution".to_string()))?;
        assert_eq!(resolved.discriminator, format!("archive|{start}|14400"));
        assert_eq!(
            resolved.url,
            format!("https://provider.example/channel/archive-{start}-14400.m3u8?token=a%2Fb&auth=secret")
        );
        let bridge = resolve_xtream_m3u_catchup_url(live_url, &catchup, &start.to_string(), "14400")?;
        assert_eq!(bridge, resolved);
        catchup.flussonic_archive_max_duration_secs = Some(1200);
        for duration in [600, 1200, 1800] {
            let resolved =
                resolve_m3u_catchup_url(live_url, &catchup, Some(&format!("utc={start}&lutc={}", start + duration)))?
                    .ok_or_else(|| TuliproxError::RepositoryM3u("Missing resolution".to_string()))?;
            assert_eq!(resolved.discriminator, format!("archive|{start}|{}", duration.min(1200)));
        }
        Ok(())
    }

    #[test]
    fn generated_flussonic_window_rejects_invalid_ranges_before_capping() {
        let mut catchup = bounded_flussonic_properties();
        catchup.flussonic_archive_max_duration_secs = Some(14400);
        for query in [
            "utc=1717200000&lutc=invalid",
            "utc=invalid&lutc=1717200000",
            "utc=1717200000&lutc=1717200000",
            "utc=1717203600&lutc=1717200000",
            "utc=1717200000&lutc=9223372036854775807",
            "v0=1717200000&v1=9223372036854775807",
            "v0=1717200000&v1=-1",
            "v0=-1&v1=864000",
            "utc=1717200000",
            "lutc=1717200000",
            "v0=1717200000&v1=864000&utc=1717200000&lutc=invalid",
        ] {
            assert!(
                resolve_m3u_catchup_url("https://provider.example/channel/mono.m3u8", &catchup, Some(query)).is_err(),
                "{query}"
            );
        }
    }

    #[test]
    fn explicit_append_rewrite_uses_live_route_marker() {
        let rewrite = build_m3u_catchup_rewrite(
            &[7u8; 16],
            "http://proxy.example",
            "alice",
            "pw",
            7,
            42,
            "http://provider.example/live/42.m3u8",
            &CatchupProperties {
                mode: Some("append".intern()),
                source: Some("?offset=-${offset}&utcstart=${timestamp}".intern()),
                ..CatchupProperties::default()
            },
        )
        .unwrap()
        .unwrap();

        assert_eq!(rewrite.mode.as_ref(), "append");
        assert!(rewrite.source.starts_with("?tuliprox-catchup="));
        assert!(rewrite.source.contains("&v0=${offset}"));
        assert!(rewrite.source.contains("&v1=${timestamp}"));
    }

    #[test]
    fn shift_rewrite_uses_direct_catchup_route() {
        let rewrite = build_m3u_catchup_rewrite(
            &[7u8; 16],
            "http://proxy.example",
            "alice",
            "pw",
            7,
            42,
            "http://provider.example/live/42.ts",
            &CatchupProperties { mode: Some("shift".intern()), ..CatchupProperties::default() },
        )
        .unwrap()
        .unwrap();

        assert_eq!(rewrite.mode.as_ref(), "default");
        assert!(rewrite.source.starts_with("http://proxy.example/m3u-catchup/"));
        assert!(rewrite.source.contains("?v0={utc}"));
        assert!(rewrite.source.contains("&v1={lutc}"));
    }

    #[test]
    fn resolve_explicit_append_template_roundtrips_collectors() {
        let resolved = resolve_m3u_catchup_url(
            "http://provider.example/live/42.m3u8",
            &CatchupProperties {
                mode: Some("append".intern()),
                source: Some("?offset=-${offset}&utcstart=${timestamp}".intern()),
                ..CatchupProperties::default()
            },
            Some("tuliprox-catchup=abc&v0=120&v1=1717200000"),
        )
        .unwrap()
        .unwrap();

        assert_eq!(resolved.url, "http://provider.example/live/42.m3u8?offset=-120&utcstart=1717200000");
        assert_eq!(resolved.discriminator, "archive|1717200000|120");
    }

    #[test]
    fn append_discriminator_embeds_archive_start_for_panel_epg() {
        assert_eq!(
            super::archive_discriminator_from_resolved_url(
                "http://provider.example/live/42.m3u8?offset=-3600&utcstart=1717200000"
            )
            .expect("valid append window")
            .as_deref(),
            Some("archive|1717200000|3600")
        );
        assert_eq!(
            super::archive_discriminator_from_resolved_url(
                "http://provider.example/live/42.ts?utc=1717200000&lutc=1717203600"
            )
            .expect("valid shift window")
            .as_deref(),
            Some("archive|1717200000|3600")
        );
    }

    #[test]
    fn append_discriminator_rejects_overflowing_i64_min_offset() {
        let result = super::archive_discriminator_from_resolved_url(
            "http://provider.example/live/42.m3u8?offset=-9223372036854775808&utcstart=1717200000",
        );
        assert!(result.is_err());
    }

    #[test]
    fn shift_discriminator_normalizes_compact_calendar_window() {
        let discriminator = super::archive_discriminator_from_resolved_url(
            "http://provider.example/live/42.ts?utc=20240101120000&lutc=20240101130000",
        )
        .expect("valid compact calendar window");

        assert_eq!(discriminator.as_deref(), Some("archive|1704110400|3600"));
    }

    #[test]
    fn m3u_catchup_rejects_invalid_windows() {
        let append = CatchupProperties {
            mode: Some("append".intern()),
            source: Some("?offset=-${offset}&utcstart=${timestamp}".intern()),
            ..CatchupProperties::default()
        };
        assert!(resolve_m3u_catchup_url("http://provider.example/live/42.m3u8", &append, Some("v0=0&v1=1717200000"),)
            .is_err());

        let shift = CatchupProperties { mode: Some("shift".intern()), ..CatchupProperties::default() };
        for query in ["utc=1717203600&lutc=1717200000", "utc=invalid&lutc=1717203600", "utc=1717200000&lutc=1717200000"]
        {
            assert!(resolve_m3u_catchup_url("http://provider.example/live/42.ts", &shift, Some(query)).is_err());
        }
    }

    #[test]
    fn resolve_explicit_append_template_merges_into_existing_query() {
        let resolved = resolve_m3u_catchup_url(
            "http://provider.example/live/42.m3u8?token=abc",
            &CatchupProperties {
                mode: Some("append".intern()),
                source: Some("?offset=-${offset}&utcstart=${timestamp}".intern()),
                ..CatchupProperties::default()
            },
            Some("tuliprox-catchup=abc&v0=120&v1=1717200000"),
        )
        .unwrap()
        .unwrap();

        assert_eq!(resolved.url, "http://provider.example/live/42.m3u8?token=abc&offset=-120&utcstart=1717200000");
    }

    #[test]
    fn resolve_default_mode_query_template_keeps_base_stream_url() {
        let resolved = resolve_m3u_catchup_url(
            "http://provider.example/live/42.ts",
            &CatchupProperties {
                mode: Some("default".intern()),
                source: Some("?playseek=${timestamp}&duration=${duration}".intern()),
                ..CatchupProperties::default()
            },
            Some("v0=1717200000&v1=120"),
        )
        .unwrap()
        .unwrap();

        assert_eq!(resolved.url, "http://provider.example/live/42.ts?playseek=1717200000&duration=120");
    }

    #[test]
    fn default_mode_query_template_rewrite_uses_append_route_marker() {
        let rewrite = build_m3u_catchup_rewrite(
            &[7u8; 16],
            "http://proxy.example",
            "alice",
            "pw",
            7,
            42,
            "http://provider.example/live/42.ts",
            &CatchupProperties {
                mode: Some("default".intern()),
                source: Some("?playseek=${timestamp}&duration=${duration}".intern()),
                ..CatchupProperties::default()
            },
        )
        .unwrap()
        .unwrap();

        assert_eq!(rewrite.mode.as_ref(), "append");
        assert!(rewrite.source.starts_with("?tuliprox-catchup="));
        assert!(rewrite.source.contains("&v0=${timestamp}"));
        assert!(rewrite.source.contains("&v1=${duration}"));
    }

    #[test]
    fn resolve_shift_template_roundtrips_collectors() {
        let resolved = resolve_m3u_catchup_url(
            "http://provider.example/live/42.ts",
            &CatchupProperties { mode: Some("shift".intern()), ..CatchupProperties::default() },
            Some("v0=20240101120000&v1=20240101130000"),
        )
        .unwrap()
        .unwrap();

        assert_eq!(resolved.url, "http://provider.example/live/42.ts?utc=20240101120000&lutc=20240101130000");
    }

    #[test]
    fn discriminator_changes_when_collectors_change() {
        let first = resolve_m3u_catchup_url(
            "http://provider.example/live/42.ts",
            &CatchupProperties { mode: Some("shift".intern()), ..CatchupProperties::default() },
            Some("v0=20240101120000&v1=20240101130000"),
        )
        .unwrap()
        .unwrap();
        let second = resolve_m3u_catchup_url(
            "http://provider.example/live/42.ts",
            &CatchupProperties { mode: Some("shift".intern()), ..CatchupProperties::default() },
            Some("v0=20240101140000&v1=20240101150000"),
        )
        .unwrap()
        .unwrap();

        assert_ne!(first.discriminator, second.discriminator);
    }

    #[test]
    fn catchup_marker_detection_is_explicit() {
        assert!(has_m3u_catchup_marker(Some(&format!("{M3U_CATCHUP_MARKER}=abc&v0=1"))));
        assert!(has_m3u_catchup_marker(Some("TULIPROX-CATCHUP=abc")));
        assert!(has_m3u_catchup_marker(Some("UTC=1784869500")));
        assert!(has_m3u_catchup_marker(Some("LUTC=1784877418")));
        assert!(!has_m3u_catchup_marker(Some("v0=1")));
        assert!(!has_m3u_catchup_marker(None));
    }

    #[test]
    fn render_template_only_strips_signs_from_offset_and_duration() -> Result<(), TuliproxError> {
        let segments = parse_template("timeshift_abs-{utc}-{duration}");
        let collectors = vec![(0, "-1784885700".to_string()), (1, "-120".to_string())];

        assert_eq!(render_template(&segments, &collectors)?, "timeshift_abs--1784885700-120");
        Ok(())
    }

    #[test]
    fn siptv_style_catchup_request_is_detected() {
        // Smart IPTV keeps `utc`/`lutc` and strips the proxy marker.
        assert!(has_m3u_catchup_marker(Some("utc=1784869500&lutc=1784877418")));
        assert!(has_m3u_catchup_marker(Some("lutc=1784877418")));
        assert!(!has_m3u_catchup_marker(Some("foo=1")));
    }

    #[test]
    fn wink_catchup_detection_requires_start_and_window() {
        assert!(has_m3u_catchup_marker(Some("utcstart=1717200000&offset=-120")));
        assert!(has_m3u_catchup_marker(Some("duration=120&utcstart=1717200000")));
        assert!(!has_m3u_catchup_marker(Some("utcstart=1717200000")));
        assert!(!has_m3u_catchup_marker(Some("start=1717200000&duration=120")));
        assert!(!has_m3u_catchup_marker(Some("timestamp=1717200000")));
    }

    #[test]
    fn resolve_append_template_from_wink_named_collectors() -> Result<(), TuliproxError> {
        let resolved = resolve_m3u_catchup_url(
            "http://provider.example/hls/channel/index.m3u8?useseq=t",
            &CatchupProperties {
                mode: Some("append".intern()),
                source: Some("?offset=-${offset}&utcstart=${timestamp}".intern()),
                ..CatchupProperties::default()
            },
            Some("offset=-120&utcstart=1717200000"),
        )?
        .ok_or_else(|| TuliproxError::RepositoryM3u("Wink catch-up URL was not resolved".to_string()))?;

        assert_eq!(
            resolved.url,
            "http://provider.example/hls/channel/index.m3u8?useseq=t&offset=-120&utcstart=1717200000"
        );
        Ok(())
    }

    #[test]
    fn wink_offset_sign_is_preserved_when_template_has_no_literal_minus() -> Result<(), TuliproxError> {
        let resolved = resolve_m3u_catchup_url(
            "http://provider.example/live/42.ts",
            &CatchupProperties {
                mode: Some("append".intern()),
                source: Some("?offset=${offset}&utcstart=${timestamp}".intern()),
                ..CatchupProperties::default()
            },
            Some("offset=-120&utcstart=1717200000"),
        )?
        .ok_or_else(|| TuliproxError::RepositoryM3u("signed Wink URL was not resolved".to_string()))?;

        assert_eq!(resolved.url, "http://provider.example/live/42.ts?offset=-120&utcstart=1717200000");
        Ok(())
    }

    #[test]
    fn resolve_append_template_derives_duration_from_utc_lutc() -> Result<(), TuliproxError> {
        let resolved = resolve_m3u_catchup_url(
            "http://provider.example/live/42.ts",
            &CatchupProperties {
                catchup_type: Some("append".intern()),
                source: Some("?offset=-${offset}&utcstart=${timestamp}".intern()),
                ..CatchupProperties::default()
            },
            Some("utc=1717200000&lutc=1717200120"),
        )?
        .ok_or_else(|| TuliproxError::RepositoryM3u("TiviMate append URL was not resolved".to_string()))?;

        assert_eq!(resolved.url, "http://provider.example/live/42.ts?offset=-120&utcstart=1717200000");
        Ok(())
    }

    #[test]
    fn resolve_shift_template_from_siptv_native_collectors() {
        // Smart IPTV strips `tuliprox-catchup`/`v0`/`v1` and forwards only
        // `utc`/`lutc`. The server must still resolve the upstream URL.
        let resolved = resolve_m3u_catchup_url(
            "http://provider.example/live/42.ts",
            &CatchupProperties { mode: Some("shift".intern()), ..CatchupProperties::default() },
            Some("utc=20240101120000&lutc=20240101130000"),
        )
        .unwrap()
        .unwrap();

        assert_eq!(resolved.url, "http://provider.example/live/42.ts?utc=20240101120000&lutc=20240101130000");
    }

    #[test]
    fn resolve_flussonic_hls_template_replaces_utc() -> Result<(), TuliproxError> {
        let resolved = resolve_m3u_catchup_url(
            "http://provider.example/channel/mono.m3u8?token=abc",
            &CatchupProperties { mode: Some("fs".intern()), ..CatchupProperties::default() },
            Some("utc=1784885700&lutc=1784899708"),
        )?
        .ok_or_else(|| TuliproxError::RepositoryM3u("HLS Flussonic URL was not resolved".to_string()))?;

        assert_eq!(resolved.url, "http://provider.example/channel/timeshift_abs-1784885700.m3u8?token=abc");
        assert!(!resolved.url.contains("%7B"));
        Ok(())
    }

    #[test]
    fn resolve_flussonic_ts_template_replaces_utc() -> Result<(), TuliproxError> {
        let resolved = resolve_m3u_catchup_url(
            "http://provider.example/channel/channel.ts?token=abc",
            &CatchupProperties { mode: Some("fs".intern()), ..CatchupProperties::default() },
            Some("utc=1784885700&lutc=1784899708"),
        )?
        .ok_or_else(|| TuliproxError::RepositoryM3u("TS Flussonic URL was not resolved".to_string()))?;

        assert_eq!(resolved.url, "http://provider.example/channel/timeshift_abs-1784885700.ts?token=abc");
        assert!(!resolved.url.contains("%7B"));
        Ok(())
    }

    #[test]
    fn flussonic_aliases_are_case_insensitive() -> Result<(), TuliproxError> {
        for mode in ["fs", "FLUSSONIC", "Flussonic-Hls", "flussonic-TS"] {
            let resolved = resolve_m3u_catchup_url(
                "http://provider.example/channel/mono.m3u8",
                &CatchupProperties { mode: Some(mode.intern()), ..CatchupProperties::default() },
                Some("utc=1784885700"),
            )?
            .ok_or_else(|| TuliproxError::RepositoryM3u(format!("mode {mode} was not resolved")))?;

            assert_eq!(resolved.url, "http://provider.example/channel/timeshift_abs-1784885700.m3u8");
        }
        Ok(())
    }

    #[test]
    fn catchup_type_flussonic_is_used_when_mode_is_missing() -> Result<(), TuliproxError> {
        let resolved = resolve_m3u_catchup_url(
            "http://provider.example/channel/channel.ts",
            &CatchupProperties { catchup_type: Some("flussonic".intern()), ..CatchupProperties::default() },
            Some("utc=1784885700"),
        )?
        .ok_or_else(|| TuliproxError::RepositoryM3u("catchup-type was not resolved".to_string()))?;

        assert_eq!(resolved.url, "http://provider.example/channel/timeshift_abs-1784885700.ts");
        Ok(())
    }

    #[test]
    fn native_flussonic_rewrite_uses_player_path_instead_of_token_source() -> Result<(), TuliproxError> {
        let rewrite = build_m3u_catchup_rewrite(
            &[7u8; 16],
            "http://proxy.example",
            "alice",
            "pw",
            7,
            42,
            "http://provider.example/ch/index.m3u8",
            &CatchupProperties {
                catchup_type: Some("flussonic".intern()),
                days: Some("3".intern()),
                ..CatchupProperties::default()
            },
        )?;

        assert!(rewrite.is_none());
        Ok(())
    }

    #[test]
    fn resolve_append_template_keeps_indexed_collectors() {
        // Plain indexed collectors without the marker must still work; this
        // is the path used by Smart STB / non-stripping clients.
        let resolved = resolve_m3u_catchup_url(
            "http://provider.example/live/42.m3u8",
            &CatchupProperties {
                mode: Some("append".intern()),
                source: Some("?offset=-${offset}&utcstart=${timestamp}".intern()),
                ..CatchupProperties::default()
            },
            Some("v0=120&v1=1717200000"),
        )
        .unwrap()
        .unwrap();

        assert_eq!(resolved.url, "http://provider.example/live/42.m3u8?offset=-120&utcstart=1717200000");
    }

    #[test]
    fn resolve_collectors_mix_named_and_indexed() {
        // A request that carries both styles should fill the template
        // placeholders without overlap.
        let resolved = resolve_m3u_catchup_url(
            "http://provider.example/live/42.ts",
            &CatchupProperties { mode: Some("shift".intern()), ..CatchupProperties::default() },
            Some("utc=20240101120000&v1=20240101130000"),
        )
        .unwrap()
        .unwrap();

        assert_eq!(resolved.url, "http://provider.example/live/42.ts?utc=20240101120000&lutc=20240101130000");
    }

    #[test]
    fn xtream_bridge_resolves_flussonic_utc_and_duration() {
        let catchup = CatchupProperties {
            mode: Some("flussonic".intern()),
            source: Some("http://provider.example/channel/video-{utc}-{duration}.m3u8".intern()),
            ..CatchupProperties::default()
        };
        let resolved = resolve_xtream_m3u_catchup_url(
            "http://provider.example/channel/index.m3u8",
            &catchup,
            "2024-01-01:00-00",
            "60",
        )
        .expect("valid Flussonic template");
        assert_eq!(resolved.url, "http://provider.example/channel/video-1704067200-3600.m3u8");
        assert_ne!(resolved.discriminator, "");
    }

    #[test]
    fn catchup_type_flussonic_wins_over_stale_append_mode() {
        let catchup = CatchupProperties {
            mode: Some("append".intern()),
            catchup_type: Some("flussonic".intern()),
            ..CatchupProperties::default()
        };

        assert!(is_xtream_m3u_catchup_supported("http://provider.example/channel/index.m3u8", &catchup));
        let resolved = resolve_xtream_m3u_catchup_url(
            "http://provider.example/channel/index.m3u8",
            &catchup,
            "2024-01-01:00-00",
            "60",
        )
        .expect("catchup-type must select the Flussonic template");

        assert_eq!(resolved.url, "http://provider.example/channel/timeshift_abs-1704067200.m3u8");
    }

    #[test]
    fn catchup_type_shift_wins_over_stale_flussonic_mode() {
        let catchup = CatchupProperties {
            mode: Some("flussonic".intern()),
            catchup_type: Some("shift".intern()),
            ..CatchupProperties::default()
        };

        let resolved = resolve_m3u_catchup_url(
            "http://provider.example/live/42.ts",
            &catchup,
            Some("utc=1704067200&lutc=1704070800"),
        )
        .expect("shift catchup resolution must succeed")
        .expect("catchup-type must select the shift template");

        assert_eq!(resolved.url, "http://provider.example/live/42.ts?utc=1704067200&lutc=1704070800");
    }

    #[test]
    fn xtream_bridge_rejects_unsupported_placeholder() {
        let catchup = CatchupProperties {
            mode: Some("flussonic".intern()),
            source: Some("http://provider.example/channel/${timestamp}.m3u8".intern()),
            ..CatchupProperties::default()
        };
        assert!(!is_xtream_m3u_catchup_supported("http://provider.example/channel/index.m3u8", &catchup));
        let err = resolve_xtream_m3u_catchup_url(
            "http://provider.example/channel/index.m3u8",
            &catchup,
            "2024-01-01:00-00",
            "60",
        )
        .unwrap_err();
        assert_eq!(err.kind(), shared::error::ErrorKind::RepositoryM3u);
    }

    #[test]
    fn xtream_bridge_rejects_invalid_start_time() {
        let catchup = CatchupProperties {
            mode: Some("flussonic".intern()),
            source: Some("http://provider.example/channel/video-{utc}-{duration}.m3u8".intern()),
            ..CatchupProperties::default()
        };
        let err = resolve_xtream_m3u_catchup_url(
            "http://provider.example/channel/index.m3u8",
            &catchup,
            "not-a-timestamp",
            "60",
        )
        .unwrap_err();
        assert_eq!(err.kind(), shared::error::ErrorKind::RepositoryM3u);
    }

    #[test]
    fn xtream_bridge_rejects_overflowing_duration_minutes() {
        let catchup = CatchupProperties {
            mode: Some("flussonic".intern()),
            source: Some("http://provider.example/channel/video-{utc}-{duration}.m3u8".intern()),
            ..CatchupProperties::default()
        };
        let err = resolve_xtream_m3u_catchup_url(
            "http://provider.example/channel/index.m3u8",
            &catchup,
            "2024-01-01:00-00",
            &u64::MAX.to_string(),
        )
        .unwrap_err();
        assert_eq!(err.kind(), shared::error::ErrorKind::RepositoryM3u);
    }

    #[test]
    fn xtream_bridge_rejects_zero_duration_and_future_start() {
        let catchup = CatchupProperties {
            mode: Some("flussonic".intern()),
            source: Some("http://provider.example/channel/video-{utc}-{duration}.m3u8".intern()),
            ..CatchupProperties::default()
        };
        assert!(resolve_xtream_m3u_catchup_url(
            "http://provider.example/channel/index.m3u8",
            &catchup,
            "1704067200",
            "0",
        )
        .is_err());

        let future = chrono::Utc::now().timestamp().saturating_add(3600).to_string();
        assert!(resolve_xtream_m3u_catchup_url("http://provider.example/channel/index.m3u8", &catchup, &future, "60",)
            .is_err());
    }

    #[test]
    fn xtream_bridge_accepts_unix_seconds_start() {
        let catchup = CatchupProperties {
            mode: Some("flussonic".intern()),
            source: Some("http://provider.example/channel/video-{utc}-{duration}.m3u8".intern()),
            ..CatchupProperties::default()
        };
        let resolved =
            resolve_xtream_m3u_catchup_url("http://provider.example/channel/index.m3u8", &catchup, "1704067200", "60")
                .expect("unix seconds start");
        assert_eq!(resolved.url, "http://provider.example/channel/video-1704067200-3600.m3u8");
    }

    #[test]
    fn flussonic_bounded_archive_template_derivation() {
        // Query and percent encoding kept byte-exact (%2B%2F%3D)
        assert_eq!(
            flussonic_bounded_archive_template("https://b.example.com/media/Channel_A/mono.m3u8?sig=%2B%2F%3D"),
            Some("https://b.example.com/media/Channel_A/archive-{utc}-{duration}.m3u8?sig=%2B%2F%3D".to_string())
        );

        // Fragment kept
        assert_eq!(
            flussonic_bounded_archive_template("https://b.example.com/media/Channel_A/mono.m3u8#frag"),
            Some("https://b.example.com/media/Channel_A/archive-{utc}-{duration}.m3u8#frag".to_string())
        );

        // Both query and fragment kept byte-exact
        assert_eq!(
            flussonic_bounded_archive_template("https://b.example.com/media/Channel_A/mono.m3u8?sig=%2B%2F%3D#frag"),
            Some("https://b.example.com/media/Channel_A/archive-{utc}-{duration}.m3u8?sig=%2B%2F%3D#frag".to_string())
        );

        // No query
        assert_eq!(
            flussonic_bounded_archive_template("https://b.example.com/media/Channel_A/mono.m3u8"),
            Some("https://b.example.com/media/Channel_A/archive-{utc}-{duration}.m3u8".to_string())
        );

        // provider:// input
        assert_eq!(
            flussonic_bounded_archive_template("provider://cdn/Channel_A/mono.m3u8?sig=%2B%2F%3D"),
            Some("provider://cdn/Channel_A/archive-{utc}-{duration}.m3u8?sig=%2B%2F%3D".to_string())
        );

        // Non-mono filename -> None
        assert_eq!(
            flussonic_bounded_archive_template("https://b.example.com/media/Channel_A/tracks-v1a1/mono.ts"),
            None
        );
        assert_eq!(flussonic_bounded_archive_template("https://b.example.com/media/Channel_A/other.m3u8"), None);

        // /index.m3u8 -> None
        assert_eq!(flussonic_bounded_archive_template("https://b.example.com/media/Channel_A/index.m3u8"), None);

        // Empty channel (https://h/mono.m3u8 -> None)
        assert_eq!(flussonic_bounded_archive_template("https://h/mono.m3u8"), None);
        assert_eq!(flussonic_bounded_archive_template("https://h//mono.m3u8"), None);
        assert_eq!(flussonic_bounded_archive_template("https://h/Ch/../mono.m3u8"), None);
        assert_eq!(
            flussonic_bounded_archive_template("https://h\\Ch\\mono.m3u8"),
            Some("https://h\\Ch\\archive-{utc}-{duration}.m3u8".to_string())
        );
        assert_eq!(flussonic_bounded_archive_template("provider://cdn/mono.m3u8"), None);
        assert_eq!(
            flussonic_bounded_archive_template("https://u@h:8443/Ch/mono.m3u8?t=1"),
            Some("https://u@h:8443/Ch/archive-{utc}-{duration}.m3u8?t=1".to_string())
        );
    }
}
