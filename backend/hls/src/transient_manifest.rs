use crate::{
    ProxySessionId, TransientResourceId, TransientResourceKind, TransientResourceRef, HLS_ACCESS_LEASE_ID_PLACEHOLDER,
};
use shared::{model::HlsStripMode, utils::CONSTANTS};
use std::{
    collections::{HashMap, HashSet},
    time::Duration,
};
use tuliprox_core::{model::StripConfig, utils::format_hls_duration_ms};
use tuliprox_parser::hls::{
    is_player_resolved_hls_uri,
    origin_manifest::{parse_attribute_list, HlsManifestWindowPolicy},
    rewrite_hls_url, strip_low_latency_hls_tag,
};
use url::Url;

pub(super) const MIN_HLS_INITIAL_VISIBLE_SEGMENTS: usize = 3;
const MAX_ACTIVE_TRANSIENT_KEY_FORMATS: usize = 8;

#[derive(Debug, Clone, PartialEq, Eq)]
enum TransientKeyFormat {
    Identity,
    Other(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum TransientKeyTransition {
    Enable(TransientKeyFormat),
    DisableIdentity,
    ConservativeEncrypted,
}

#[derive(Debug, Clone, Default)]
struct TransientEncryptionState {
    identity_active: bool,
    other_active_formats: HashSet<String>,
    conservative_encrypted: bool,
}

impl TransientEncryptionState {
    fn apply_key_tag(&mut self, line: &str) {
        match parse_transient_key_transition(line) {
            TransientKeyTransition::Enable(TransientKeyFormat::Identity) => self.identity_active = true,
            TransientKeyTransition::Enable(TransientKeyFormat::Other(key_format)) => {
                if self.other_active_formats.len() < MAX_ACTIVE_TRANSIENT_KEY_FORMATS
                    || self.other_active_formats.contains(&key_format)
                {
                    self.other_active_formats.insert(key_format);
                } else {
                    self.conservative_encrypted = true;
                }
            }
            TransientKeyTransition::DisableIdentity => self.identity_active = false,
            TransientKeyTransition::ConservativeEncrypted => self.conservative_encrypted = true,
        }
    }

    fn encrypted_media(&self) -> bool {
        self.identity_active || !self.other_active_formats.is_empty() || self.conservative_encrypted
    }
}

/// Result of a transient passthrough manifest rewrite.
#[derive(Debug, Clone)]
pub struct TransientRewriteResult {
    pub body: String,
    pub resources: Vec<TransientResourceRef>,
    pub checkpoint: TransientRewriteCheckpoint,
    pub processed_line_count: usize,
}

/// Opaque semantic state needed to safely rewrite an append-only EVENT suffix.
#[derive(Debug, Clone, Default)]
pub struct TransientRewriteCheckpoint {
    encryption_state: TransientEncryptionState,
    origin_account_generation: u64,
}

#[derive(Debug, Clone, Copy, Default, Eq, PartialEq)]
pub struct TransientRewriteOptions {
    pub handoff_discontinuity_sequence: Option<u64>,
    /// Separates account-dependent resources without changing their concrete origin URL.
    pub origin_account_generation: u64,
}

/// Rewrites only HLS URI surfaces to transient live-HLS proxy resources.
pub struct TransientManifestRewriter;

impl TransientManifestRewriter {
    /// Rewrites HLS URI surfaces to transient proxy resources.
    ///
    /// `final_manifest_url` must be the concrete URL of the manifest that was actually fetched. For provider-url
    /// failover and HTTP redirects this can be the selected mirror or final CDN/origin host. Relative segment, MAP and
    /// key URIs are resolved against this URL so transient resource fetches keep working after redirects.
    #[cfg(test)]
    pub fn rewrite(
        body: &str,
        final_manifest_url: &str,
        proxy_session_id: &ProxySessionId,
        reverse_proxy_rewrite_secret: &[u8],
        now_ms: u64,
        ttl_ms: u64,
    ) -> TransientRewriteResult {
        Self::rewrite_with_options(
            body,
            final_manifest_url,
            proxy_session_id,
            reverse_proxy_rewrite_secret,
            now_ms,
            ttl_ms,
            TransientRewriteOptions::default(),
        )
    }

    /// Rewrites HLS URI surfaces to transient proxy resources with extra rendering options.
    ///
    /// Keep `final_manifest_url` aligned with the actual fetched manifest URL. Passing the original `provider://` input
    /// URL or a pre-redirect URL would make relative transient resources point at the wrong fetch target.
    pub fn rewrite_with_options(
        body: &str,
        final_manifest_url: &str,
        proxy_session_id: &ProxySessionId,
        reverse_proxy_rewrite_secret: &[u8],
        now_ms: u64,
        ttl_ms: u64,
        options: TransientRewriteOptions,
    ) -> TransientRewriteResult {
        let mut result = rewrite_transient_fragment(
            body,
            final_manifest_url,
            proxy_session_id,
            reverse_proxy_rewrite_secret,
            now_ms,
            ttl_ms,
            TransientRewriteCheckpoint {
                origin_account_generation: options.origin_account_generation,
                ..TransientRewriteCheckpoint::default()
            },
        );
        if let Some(discontinuity_sequence) = options.handoff_discontinuity_sequence {
            result.body = apply_handoff_discontinuity_boundary(&result.body, discontinuity_sequence);
        }
        result
    }

    /// Rewrites only a complete append-only suffix, continuing encryption state from the previous body.
    pub fn rewrite_append(
        suffix: &str,
        final_manifest_url: &str,
        proxy_session_id: &ProxySessionId,
        reverse_proxy_rewrite_secret: &[u8],
        now_ms: u64,
        ttl_ms: u64,
        checkpoint: TransientRewriteCheckpoint,
    ) -> TransientRewriteResult {
        rewrite_transient_fragment(
            suffix,
            final_manifest_url,
            proxy_session_id,
            reverse_proxy_rewrite_secret,
            now_ms,
            ttl_ms,
            checkpoint,
        )
    }
}

fn rewrite_transient_fragment(
    body: &str,
    final_manifest_url: &str,
    proxy_session_id: &ProxySessionId,
    reverse_proxy_rewrite_secret: &[u8],
    now_ms: u64,
    ttl_ms: u64,
    mut checkpoint: TransientRewriteCheckpoint,
) -> TransientRewriteResult {
    let mut rewritten_body = String::with_capacity(body.len());
    let mut resources = HashMap::<TransientResourceId, TransientResourceRef>::new();
    let mut processed_line_count = 0_usize;

    {
        let mut rewrite_context = TransientResourceRewriteContext {
            final_manifest_url,
            proxy_session_id,
            reverse_proxy_rewrite_secret,
            now_ms,
            ttl_ms,
            resources: &mut resources,
            origin_account_generation: checkpoint.origin_account_generation,
        };
        for part in body.split_inclusive('\n') {
            processed_line_count = processed_line_count.saturating_add(1);
            let (line, line_ending) = split_line_ending(part);
            if line.trim().starts_with("#EXT-X-KEY:") {
                checkpoint.encryption_state.apply_key_tag(line);
            }
            let Some(line) = strip_low_latency_hls_tag(line) else {
                continue;
            };
            let encrypted_media = checkpoint.encryption_state.encrypted_media();
            let Some(rewritten_line) = rewrite_context.rewrite_line(&line, encrypted_media) else {
                continue;
            };
            rewritten_body.push_str(&rewritten_line);
            rewritten_body.push_str(line_ending);
        }
    }

    if body.is_empty() {
        return TransientRewriteResult {
            body: rewritten_body,
            resources: Vec::new(),
            checkpoint,
            processed_line_count,
        };
    }

    TransientRewriteResult {
        body: rewritten_body,
        resources: resources.into_values().collect(),
        checkpoint,
        processed_line_count,
    }
}

pub fn materialize_transient_provisioning_handoff_view(
    origin_body: &str,
    previous_provisioning_body: Option<&str>,
    window_policy: HlsManifestWindowPolicy,
    strip: &StripConfig,
    provisioning_segment_duration_ms: u64,
) -> Option<String> {
    if window_policy.preserves_full_manifest() {
        return None;
    }
    let previous_provisioning_body = previous_provisioning_body?;
    // Provisioning segments are local clear MPEG-TS. Splicing them ahead of encrypted
    // origin media would either place clear bytes under an active key or require a
    // MEDIA-SEQUENCE rewrite that changes the implicit AES-128 IV. Keep the rewritten
    // origin-only handoff view for every encrypted/unsupported encryption method.
    if transient_manifest_contains_encrypted_media(origin_body) {
        return None;
    }
    let origin_lines = manifest_lines(origin_body);
    let origin_units = media_segment_units(&origin_lines);
    if origin_units.is_empty() {
        return None;
    }

    let origin_window_segments = configured_strip_segments(strip, &origin_lines, &origin_units)
        .saturating_add(MIN_HLS_INITIAL_VISIBLE_SEGMENTS)
        .min(origin_units.len());
    let origin_window_start = origin_units.len().saturating_sub(origin_window_segments);
    let origin_batch_segments = origin_window_segments.min(MIN_HLS_INITIAL_VISIBLE_SEGMENTS);
    if origin_batch_segments == 0 {
        return None;
    }
    let selected_origin_units = &origin_units[origin_window_start..origin_window_start + origin_batch_segments];

    let previous_lines = manifest_lines(previous_provisioning_body);
    let previous_units = media_segment_units(&previous_lines);
    if previous_units.is_empty() {
        return None;
    }
    let provisioning_tail_segments =
        TARGET_TRANSIENT_HANDOFF_SEGMENTS.saturating_sub(origin_batch_segments).saturating_sub(1);
    let selected_previous_units = previous_units
        .len()
        .checked_sub(provisioning_tail_segments)
        .map_or(previous_units.as_slice(), |start| &previous_units[start..]);
    let gap_unit = selected_previous_units.last().copied().or_else(|| previous_units.last().copied())?;

    let first_origin_unit = origin_units[0];
    let media_sequence = handoff_provisioning_media_sequence(
        &previous_lines,
        &previous_units,
        previous_units.len().saturating_sub(selected_previous_units.len()),
    );
    let mut rewritten =
        String::with_capacity(origin_body.len().saturating_add(previous_provisioning_body.len()).saturating_add(64));
    for line in &origin_lines[..first_origin_unit.start] {
        if line.line.trim().starts_with("#EXT-X-MEDIA-SEQUENCE:") {
            if let Some(media_sequence) = media_sequence {
                rewritten.push_str("#EXT-X-MEDIA-SEQUENCE:");
                rewritten.push_str(&media_sequence.to_string());
                rewritten.push_str(line.ending);
                continue;
            }
        }
        rewritten.push_str(line.line);
        rewritten.push_str(line.ending);
    }
    append_manifest_block_separator(&mut rewritten);
    for unit in selected_previous_units {
        append_media_unit_with_duration_override(
            &mut rewritten,
            &previous_lines,
            *unit,
            Some(provisioning_segment_duration_ms),
        );
    }
    append_manifest_block_separator(&mut rewritten);
    append_gap_media_unit(&mut rewritten, &previous_lines, gap_unit, provisioning_segment_duration_ms);
    append_manifest_block_separator(&mut rewritten);
    for (index, unit) in selected_origin_units.iter().enumerate() {
        if index == 0 && !media_unit_has_discontinuity(&origin_lines, *unit) {
            rewritten.push_str("#EXT-X-DISCONTINUITY\n");
        }
        append_media_unit_with_duration_override(&mut rewritten, &origin_lines, *unit, None);
    }

    Some(rewritten)
}

pub fn apply_transient_discontinuity_sequence(body: &str, discontinuity_sequence: u64) -> String {
    let lines = manifest_lines(body);
    let existing_sequence_index = lines.iter().position(|line| is_discontinuity_sequence_tag(line.line.trim()));
    let insert_sequence_index = existing_sequence_index.unwrap_or_else(|| discontinuity_sequence_insert_index(&lines));

    let mut rewritten = String::with_capacity(body.len().saturating_add(40));
    for index in 0..=lines.len() {
        if existing_sequence_index.is_none() && index == insert_sequence_index {
            rewritten.push_str("#EXT-X-DISCONTINUITY-SEQUENCE:");
            rewritten.push_str(&discontinuity_sequence.to_string());
            rewritten.push('\n');
        }
        if index == lines.len() {
            break;
        }
        if existing_sequence_index == Some(index) {
            rewritten.push_str("#EXT-X-DISCONTINUITY-SEQUENCE:");
            rewritten.push_str(&discontinuity_sequence.to_string());
            rewritten.push_str(lines[index].ending);
        } else {
            rewritten.push_str(lines[index].line);
            rewritten.push_str(lines[index].ending);
        }
    }
    rewritten
}

pub fn transient_discontinuity_sequence(body: &str) -> Option<u64> {
    manifest_lines(body).iter().find_map(|line| parse_discontinuity_sequence(line.line))
}

pub fn transient_visible_discontinuity_count(body: &str) -> u64 {
    u64::try_from(manifest_lines(body).iter().filter(|line| is_discontinuity_tag(line.line.trim())).count())
        .unwrap_or(u64::MAX)
}

struct TransientResourceRewriteContext<'a> {
    final_manifest_url: &'a str,
    proxy_session_id: &'a ProxySessionId,
    reverse_proxy_rewrite_secret: &'a [u8],
    now_ms: u64,
    ttl_ms: u64,
    resources: &'a mut HashMap<TransientResourceId, TransientResourceRef>,
    origin_account_generation: u64,
}

impl TransientResourceRewriteContext<'_> {
    /// `None` drops a line that names a URI the proxy must not use.
    fn rewrite_line(&mut self, line: &str, encrypted_media: bool) -> Option<String> {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            return Some(line.to_string());
        }

        if trimmed.starts_with("#EXT-X-KEY:") {
            return self.rewrite_uri_attribute(line, false, TransientResourceKind::Key);
        }
        if trimmed.starts_with("#EXT-X-MAP:") {
            return self.rewrite_uri_attribute(line, false, TransientResourceKind::Map);
        }
        if trimmed.starts_with("#EXT-X-PART:")
            || (trimmed.starts_with("#EXT-X-PRELOAD-HINT:") && trimmed.contains("TYPE=PART"))
        {
            return self.rewrite_uri_attribute(line, encrypted_media, TransientResourceKind::Part);
        }
        if trimmed.starts_with('#') && CONSTANTS.re_hls_uri.is_match(line) {
            return self.rewrite_uri_attribute(line, encrypted_media, TransientResourceKind::Other);
        }
        if trimmed.starts_with('#') {
            return Some(line.to_string());
        }

        self.rewrite_resource_uri(trimmed, encrypted_media, TransientResourceKind::Segment).map(|(uri, _)| uri)
    }

    fn rewrite_uri_attribute(
        &mut self,
        line: &str,
        encrypted_media: bool,
        kind: TransientResourceKind,
    ) -> Option<String> {
        let Some(caps) = CONSTANTS.re_hls_uri.captures(line) else {
            return Some(line.to_string());
        };
        let uri = &caps[1];
        if is_player_resolved_hls_uri(uri) {
            return Some(line.to_string());
        }
        let (proxy_uri, _) = self.rewrite_resource_uri(uri, encrypted_media, kind)?;
        Some(CONSTANTS.re_hls_uri.replace(line, format!(r#"URI="{proxy_uri}""#)).to_string())
    }

    fn rewrite_resource_uri(
        &mut self,
        uri: &str,
        encrypted_media: bool,
        kind: TransientResourceKind,
    ) -> Option<(String, TransientResourceId)> {
        // Resolve against the final fetched manifest URL, not the configured provider:// entry or pre-redirect URL.
        let resolved_origin_uri = rewrite_hls_url(self.final_manifest_url, uri)?.into_owned();
        let extension = extension_for_resource(&resolved_origin_uri, kind);
        let mut resource = TransientResourceRef::new(
            kind,
            resolved_origin_uri,
            self.reverse_proxy_rewrite_secret,
            self.now_ms,
            self.ttl_ms,
            Some(extension.clone()),
        );
        resource.scope_to_origin_account(self.origin_account_generation, self.reverse_proxy_rewrite_secret);
        resource.encrypted_media = encrypted_media;
        let resource_id = resource.id.clone();
        self.resources
            .entry(resource_id.clone())
            .and_modify(|existing| {
                resource.encrypted_media |= existing.encrypted_media;
                *existing = resource.clone();
            })
            .or_insert(resource);
        Some((
            format!(
                "/hls/shared/live/{}/{}/r/{}.{}",
                self.proxy_session_id.0, HLS_ACCESS_LEASE_ID_PLACEHOLDER, resource_id.0, extension
            ),
            resource_id,
        ))
    }
}

fn parse_transient_key_transition(line: &str) -> TransientKeyTransition {
    let Some(attributes) = line.trim().strip_prefix("#EXT-X-KEY:").and_then(parse_attribute_list) else {
        return TransientKeyTransition::ConservativeEncrypted;
    };
    let Some(method) = attributes.get("METHOD") else {
        return TransientKeyTransition::ConservativeEncrypted;
    };
    if method.eq_ignore_ascii_case("NONE") {
        return if attributes.len() == 1 {
            TransientKeyTransition::DisableIdentity
        } else {
            TransientKeyTransition::ConservativeEncrypted
        };
    }
    if !attributes.contains_key("URI") {
        return TransientKeyTransition::ConservativeEncrypted;
    }
    match attributes.get("KEYFORMAT") {
        None => TransientKeyTransition::Enable(TransientKeyFormat::Identity),
        Some(key_format) if key_format.eq_ignore_ascii_case("identity") => {
            TransientKeyTransition::Enable(TransientKeyFormat::Identity)
        }
        Some(key_format) => TransientKeyTransition::Enable(TransientKeyFormat::Other(key_format.to_ascii_lowercase())),
    }
}

fn key_tag_enables_encryption(line: &str) -> bool {
    !matches!(parse_transient_key_transition(line), TransientKeyTransition::DisableIdentity)
}

fn transient_manifest_contains_encrypted_media(body: &str) -> bool {
    body.lines().map(str::trim).any(|line| {
        line.starts_with("#EXT-X-SESSION-KEY:") || (line.starts_with("#EXT-X-KEY:") && key_tag_enables_encryption(line))
    })
}

fn extension_for_resource(resolved_origin_uri: &str, kind: TransientResourceKind) -> String {
    extract_extension(resolved_origin_uri)
        .filter(|extension| extension.bytes().all(|byte| byte.is_ascii_alphanumeric()))
        .map_or_else(|| fallback_extension(kind).to_string(), |extension| extension.to_ascii_lowercase())
}

fn extract_extension(resolved_origin_uri: &str) -> Option<String> {
    if let Ok(url) = Url::parse(resolved_origin_uri) {
        return url
            .path_segments()
            .and_then(Iterator::last)
            .and_then(|file_name| file_name.rsplit_once('.').map(|(_, extension)| extension.to_string()))
            .filter(|extension| !extension.is_empty());
    }

    let without_query = resolved_origin_uri.split_once('?').map_or(resolved_origin_uri, |(path, _)| path);
    let without_fragment = without_query.split_once('#').map_or(without_query, |(path, _)| path);
    without_fragment
        .rsplit_once('.')
        .map(|(_, extension)| extension.to_string())
        .filter(|extension| !extension.is_empty())
}

fn fallback_extension(kind: TransientResourceKind) -> &'static str {
    match kind {
        TransientResourceKind::Key => "key",
        TransientResourceKind::Map => "mp4",
        TransientResourceKind::Segment | TransientResourceKind::Part | TransientResourceKind::Other => "bin",
    }
}

fn split_line_ending(part: &str) -> (&str, &str) {
    if let Some(line) = part.strip_suffix("\r\n") {
        (line, "\r\n")
    } else if let Some(line) = part.strip_suffix('\n') {
        (line, "\n")
    } else {
        (part, "")
    }
}

#[derive(Debug, Clone, Copy)]
pub(super) struct ManifestLine<'a> {
    pub(super) line: &'a str,
    pub(super) ending: &'a str,
}

#[derive(Debug, Clone, Copy)]
pub(super) struct MediaSegmentUnit {
    pub(super) start: usize,
    pub(super) end: usize,
}

impl MediaSegmentUnit {
    pub(super) const fn contains(self, index: usize) -> bool { self.start <= index && index <= self.end }
}

pub(super) fn manifest_lines(body: &str) -> Vec<ManifestLine<'_>> {
    body.split_inclusive('\n')
        .map(|part| {
            let (line, ending) = split_line_ending(part);
            ManifestLine { line, ending }
        })
        .collect()
}

pub(super) fn media_segment_units(lines: &[ManifestLine<'_>]) -> Vec<MediaSegmentUnit> {
    let mut units = Vec::new();
    let mut unit_start = None;
    for (index, line) in lines.iter().enumerate() {
        let trimmed = line.line.trim();
        if is_segment_unit_tag(trimmed) {
            unit_start.get_or_insert(index);
            continue;
        }
        if trimmed.is_empty() {
            continue;
        }
        if trimmed.starts_with('#') {
            unit_start = None;
            continue;
        }
        let start = unit_start.take().unwrap_or(index);
        units.push(MediaSegmentUnit { start, end: index });
    }
    units
}

pub(super) fn configured_strip_segments(
    strip: &StripConfig,
    lines: &[ManifestLine<'_>],
    units: &[MediaSegmentUnit],
) -> usize {
    match strip.mode {
        HlsStripMode::Segments => usize::try_from(strip.value).unwrap_or(usize::MAX),
        HlsStripMode::Seconds => {
            let target_ms = strip.value.saturating_mul(1_000);
            let mut accumulated_ms = 0_u64;
            let mut strip_segments = 0_usize;
            for unit in units.iter().rev() {
                strip_segments = strip_segments.saturating_add(1);
                accumulated_ms = accumulated_ms.saturating_add(segment_duration_ms(lines, *unit));
                if accumulated_ms >= target_ms {
                    break;
                }
            }
            strip_segments
        }
    }
}

fn segment_duration_ms(lines: &[ManifestLine<'_>], unit: MediaSegmentUnit) -> u64 {
    lines[unit.start..=unit.end]
        .iter()
        .find_map(|line| {
            let trimmed = line.line.trim();
            let extinf_value = trimmed.strip_prefix("#EXTINF:")?;
            let duration = extinf_value.split_once(',').map_or(extinf_value, |(value, _)| value);
            duration_ms_from_extinf(duration)
        })
        .unwrap_or(0)
}

const TARGET_TRANSIENT_HANDOFF_SEGMENTS: usize = 6;

fn append_media_unit_with_duration_override(
    output: &mut String,
    lines: &[ManifestLine<'_>],
    unit: MediaSegmentUnit,
    duration_ms: Option<u64>,
) {
    for line in &lines[unit.start..=unit.end] {
        if line.line.trim().starts_with("#EXTINF:") {
            if let Some(duration_ms) = duration_ms {
                output.push_str("#EXTINF:");
                output.push_str(&format_hls_duration_ms(duration_ms));
                output.push(',');
                output.push_str(line.ending);
                continue;
            }
        }
        output.push_str(line.line);
        output.push_str(line.ending);
    }
}

fn append_gap_media_unit(output: &mut String, lines: &[ManifestLine<'_>], unit: MediaSegmentUnit, duration_ms: u64) {
    output.push_str("#EXT-X-GAP\n");
    let uri_index = lines[unit.start..=unit.end]
        .iter()
        .rposition(|line| {
            let trimmed = line.line.trim();
            !trimmed.is_empty() && !trimmed.starts_with('#')
        })
        .map(|relative_index| unit.start + relative_index);
    if let Some(uri_index) = uri_index {
        output.push_str("#EXTINF:");
        output.push_str(&format_hls_duration_ms(duration_ms));
        output.push(',');
        output.push_str(lines[uri_index].ending);
        output.push_str(lines[uri_index].line);
        output.push_str(lines[uri_index].ending);
    }
}

fn append_manifest_block_separator(output: &mut String) {
    if output.is_empty() || output.ends_with("\n\n") {
        return;
    }
    if !output.ends_with('\n') {
        output.push('\n');
    }
    output.push('\n');
}

fn media_unit_has_discontinuity(lines: &[ManifestLine<'_>], unit: MediaSegmentUnit) -> bool {
    lines[unit.start..=unit.end].iter().any(|line| is_discontinuity_tag(line.line.trim()))
}

fn handoff_provisioning_media_sequence(
    lines: &[ManifestLine<'_>],
    units: &[MediaSegmentUnit],
    selected_unit_start: usize,
) -> Option<u64> {
    let media_sequence = lines.iter().find_map(|line| parse_media_sequence(line.line))?;
    if selected_unit_start >= units.len() {
        return None;
    }
    Some(media_sequence.saturating_add(u64::try_from(selected_unit_start).ok()?))
}

fn parse_media_sequence(line: &str) -> Option<u64> {
    line.trim().strip_prefix("#EXT-X-MEDIA-SEQUENCE:")?.trim().parse().ok()
}

fn apply_handoff_discontinuity_boundary(body: &str, handoff_discontinuity_sequence: u64) -> String {
    let lines = manifest_lines(body);
    let origin_discontinuity_sequence =
        lines.iter().find_map(|line| parse_discontinuity_sequence(line.line)).unwrap_or(0);
    let effective_discontinuity_sequence = origin_discontinuity_sequence.saturating_add(handoff_discontinuity_sequence);
    let existing_sequence_index = lines.iter().position(|line| is_discontinuity_sequence_tag(line.line.trim()));
    let insert_sequence_index = existing_sequence_index.unwrap_or_else(|| discontinuity_sequence_insert_index(&lines));
    let first_segment = first_media_segment_boundary(&lines);

    let mut rewritten = String::with_capacity(body.len().saturating_add(64));
    for index in 0..=lines.len() {
        if existing_sequence_index.is_none() && index == insert_sequence_index {
            rewritten.push_str("#EXT-X-DISCONTINUITY-SEQUENCE:");
            rewritten.push_str(&effective_discontinuity_sequence.to_string());
            rewritten.push('\n');
        }
        if let Some((boundary_index, has_discontinuity)) = first_segment {
            if !has_discontinuity && index == boundary_index {
                rewritten.push_str("#EXT-X-DISCONTINUITY\n");
            }
        }
        if index == lines.len() {
            break;
        }
        if existing_sequence_index == Some(index) {
            rewritten.push_str("#EXT-X-DISCONTINUITY-SEQUENCE:");
            rewritten.push_str(&effective_discontinuity_sequence.to_string());
            rewritten.push_str(lines[index].ending);
        } else {
            rewritten.push_str(lines[index].line);
            rewritten.push_str(lines[index].ending);
        }
    }
    rewritten
}

fn discontinuity_sequence_insert_index(lines: &[ManifestLine<'_>]) -> usize {
    lines
        .iter()
        .position(|line| line.line.trim().starts_with("#EXT-X-MEDIA-SEQUENCE:"))
        .or_else(|| lines.iter().position(|line| line.line.trim().starts_with("#EXT-X-TARGETDURATION:")))
        .or_else(|| lines.iter().position(|line| line.line.trim() == "#EXTM3U"))
        .map_or(0, |index| index + 1)
}

fn first_media_segment_boundary(lines: &[ManifestLine<'_>]) -> Option<(usize, bool)> {
    let mut unit_start = None;
    let mut unit_has_discontinuity = false;
    for (index, line) in lines.iter().enumerate() {
        let trimmed = line.line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if is_media_segment_unit_tag(trimmed) {
            unit_start.get_or_insert(index);
            if is_discontinuity_tag(trimmed) {
                unit_has_discontinuity = true;
            }
            continue;
        }
        if trimmed.starts_with('#') {
            unit_start = None;
            unit_has_discontinuity = false;
            continue;
        }
        return Some((unit_start.unwrap_or(index), unit_has_discontinuity));
    }
    None
}

fn parse_discontinuity_sequence(line: &str) -> Option<u64> {
    line.trim().strip_prefix("#EXT-X-DISCONTINUITY-SEQUENCE:")?.trim().parse().ok()
}

fn is_discontinuity_sequence_tag(line: &str) -> bool { line.starts_with("#EXT-X-DISCONTINUITY-SEQUENCE:") }

fn is_discontinuity_tag(line: &str) -> bool { line == "#EXT-X-DISCONTINUITY" }

fn duration_ms_from_extinf(value: &str) -> Option<u64> {
    let seconds = value.trim().parse::<f64>().ok()?;
    if !seconds.is_finite() || seconds.is_sign_negative() {
        return None;
    }
    u64::try_from(Duration::from_secs_f64(seconds).as_millis()).ok()
}

fn is_segment_unit_tag(line: &str) -> bool { is_media_segment_unit_tag(line) }

fn is_media_segment_unit_tag(line: &str) -> bool {
    line.starts_with("#EXTINF:")
        || line.starts_with("#EXT-X-BYTERANGE:")
        || line.starts_with("#EXT-X-PROGRAM-DATE-TIME:")
        || is_discontinuity_tag(line)
}

pub(super) const fn strip_mode_log_value(mode: HlsStripMode) -> &'static str {
    match mode {
        HlsStripMode::Segments => "segments",
        HlsStripMode::Seconds => "seconds",
    }
}

#[cfg(test)]
mod tests {
    use super::{
        apply_transient_discontinuity_sequence, materialize_transient_provisioning_handoff_view,
        transient_discontinuity_sequence, TransientManifestRewriter, TransientRewriteOptions,
    };
    use crate::{transient::build_transient_resource_id, ProxySessionId, TransientResourceKind};
    use shared::model::HlsStripMode;
    use tuliprox_core::model::StripConfig;
    use tuliprox_parser::hls::origin_manifest::{parse_manifest_semantics, HlsManifestWindowPolicy};

    const BASE_URL: &str = "http://origin.example.com/live/final/index.m3u8";

    fn rewrite(body: &str) -> crate::transient_manifest::TransientRewriteResult {
        TransientManifestRewriter::rewrite(
            body,
            BASE_URL,
            &ProxySessionId("proxy-id".to_string()),
            b"secret",
            100,
            1_000,
        )
    }

    fn rewrite_with_handoff(body: &str) -> crate::transient_manifest::TransientRewriteResult {
        TransientManifestRewriter::rewrite_with_options(
            body,
            BASE_URL,
            &ProxySessionId("proxy-id".to_string()),
            b"secret",
            100,
            1_000,
            TransientRewriteOptions { handoff_discontinuity_sequence: Some(0), ..TransientRewriteOptions::default() },
        )
    }

    #[test]
    fn ext_x_key_uri_is_rewritten_without_changing_other_attributes() {
        let result = rewrite("#EXTM3U\n#EXT-X-KEY:METHOD=AES-128,URI=\"keys/key.bin\",IV=0x1\n#EXTINF:4.0,\nseg.ts\n");

        assert!(result
            .body
            .contains("#EXT-X-KEY:METHOD=AES-128,URI=\"/hls/shared/live/proxy-id/__hls_access_lease_id__/r/"));
        assert!(result.body.contains(".bin\",IV=0x1"));
        assert!(!result.body.contains("keys/key.bin"));
    }

    #[test]
    fn transient_resources_track_segment_local_encryption_and_method_none() {
        let result = rewrite(
            "#EXTM3U\n#EXT-X-KEY:METHOD=AES-128,URI=\"key.bin\"\n#EXTINF:4,\nencrypted.ts\n\
             #EXT-X-KEY:METHOD=NONE\n#EXTINF:4,\nclear.ts\n",
        );
        let encrypted = result
            .resources
            .iter()
            .find(|resource| resource.resolved_origin_uri.ends_with("encrypted.ts"))
            .expect("encrypted segment resource");
        let clear = result
            .resources
            .iter()
            .find(|resource| resource.resolved_origin_uri.ends_with("clear.ts"))
            .expect("clear segment resource");

        assert!(encrypted.encrypted_media);
        assert!(!clear.encrypted_media);
    }

    #[test]
    fn append_rewrite_inherits_encryption_and_processes_only_the_suffix() {
        let first = rewrite(
            "#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXT-X-PLAYLIST-TYPE:EVENT\n\
             #EXT-X-KEY:METHOD=AES-128,URI=\"key.bin\"\n#EXTINF:4,\nfirst.ts\n",
        );
        let appended = TransientManifestRewriter::rewrite_append(
            "#EXTINF:4,\nsecond.ts\n",
            BASE_URL,
            &ProxySessionId("proxy-id".to_string()),
            b"secret",
            200,
            1_000,
            first.checkpoint,
        );
        let segment = appended
            .resources
            .iter()
            .find(|resource| resource.resolved_origin_uri.ends_with("second.ts"))
            .expect("appended segment");

        assert!(segment.encrypted_media);
        assert_eq!(appended.processed_line_count, 2);
        assert_eq!(appended.resources.len(), 1);
    }

    #[test]
    fn method_none_clears_identity_without_clearing_an_active_non_identity_keyformat() {
        let result = rewrite(
            "#EXTM3U\n\
             #EXT-X-KEY:METHOD=AES-128,URI=\"identity.bin\"\n\
             #EXT-X-KEY:METHOD=SAMPLE-AES,URI=\"drm.bin\",KEYFORMAT=\"com.example.drm\"\n\
             #EXTINF:4,\nbefore-none.ts\n\
             #EXT-X-KEY:METHOD=NONE\n\
             #EXTINF:4,\nafter-none.ts\n",
        );
        let after_none = result
            .resources
            .iter()
            .find(|resource| resource.resolved_origin_uri.ends_with("after-none.ts"))
            .expect("segment after identity reset");

        assert!(after_none.encrypted_media);
    }

    #[test]
    fn malformed_key_tag_keeps_following_media_conservatively_encrypted() {
        let result = rewrite("#EXTM3U\n#EXT-X-KEY:URI=\"key.bin\"\n#EXTINF:4,\nsegment.ts\n");
        let segment = result
            .resources
            .iter()
            .find(|resource| resource.resolved_origin_uri.ends_with("segment.ts"))
            .expect("segment after malformed key");

        assert!(segment.encrypted_media);
    }

    #[test]
    fn segment_uri_lines_are_rewritten_to_transient_resources() {
        let result = rewrite("#EXTM3U\n#EXTINF:4.0,\nmedia/seg001.ts\n");

        assert!(result.body.contains("/hls/shared/live/proxy-id/__hls_access_lease_id__/r/"));
        assert!(result.body.contains(".ts"));
        assert!(!result.body.contains("media/seg001.ts"));
    }

    #[test]
    fn ext_x_map_uri_is_rewritten_without_changing_other_attributes() {
        let result = rewrite("#EXTM3U\n#EXT-X-MAP:URI=\"init.mp4\",BYTERANGE=\"10@5\"\n#EXTINF:4.0,\nseg.m4s\n");

        assert!(result.body.contains("#EXT-X-MAP:URI=\"/hls/shared/live/proxy-id/__hls_access_lease_id__/r/"));
        assert!(result.body.contains(".mp4\",BYTERANGE=\"10@5\""));
        assert!(!result.body.contains("init.mp4"));
    }

    #[test]
    fn byterange_and_media_sequence_remain_unchanged() {
        let result = rewrite("#EXTM3U\n#EXT-X-MEDIA-SEQUENCE:42\n#EXT-X-BYTERANGE:100@200\n#EXTINF:4.0,\nseg.ts\n");

        assert!(result.body.contains("#EXT-X-MEDIA-SEQUENCE:42"));
        assert!(result.body.contains("#EXT-X-BYTERANGE:100@200"));
    }

    #[test]
    fn transient_output_never_uses_legacy_hls_token_route() {
        let result = rewrite(
            "#EXTM3U\n#EXT-X-KEY:METHOD=AES-128,URI=\"key.bin\"\n#EXT-X-MAP:URI=\"init.mp4\"\n#EXTINF:4.0,\nseg.ts\n",
        );

        assert!(!result.body.contains("/hls/user/pass/"));
        assert!(!result.body.contains("key.bin"));
        assert!(!result.body.contains("init.mp4"));
        assert!(!result.body.contains("seg.ts"));
        assert_eq!(result.body.matches("/hls/shared/live/proxy-id/__hls_access_lease_id__/r/").count(), 3);
    }

    #[test]
    fn low_latency_tags_are_removed_from_transient_playlist() {
        let result = rewrite(
            "#EXTM3U\n#EXT-X-SERVER-CONTROL:CAN-BLOCK-RELOAD=YES,PART-HOLD-BACK=0.75,HOLD-BACK=6\n\
             #EXT-X-PART-INF:PART-TARGET=0.25\n#EXT-X-PART:DURATION=0.25,URI=\"parts/part001.m4s\"\n\
             #EXTINF:2.0,\nseg.ts\n#EXT-X-PRELOAD-HINT:TYPE=PART,URI=\"parts/part002.m4s\"\n",
        );

        assert!(result.body.starts_with("#EXTM3U\n#EXT-X-SERVER-CONTROL:HOLD-BACK=6\n#EXTINF:2.0,\n"));
        assert!(!result.body.contains("PART"));
        assert_eq!(result.resources.len(), 1);
        assert_eq!(result.resources[0].kind, TransientResourceKind::Segment);
    }

    #[test]
    fn same_origin_uri_uses_same_transient_resource_id() {
        let result = rewrite("#EXTM3U\n#EXTINF:4.0,\nseg.ts\n#EXTINF:4.0,\n./seg.ts\n");
        let expected = build_transient_resource_id("http://origin.example.com/live/final/seg.ts", b"secret");

        assert_eq!(result.resources.len(), 1);
        assert_eq!(result.resources[0].id, expected);
        assert_eq!(result.body.matches(&expected.0).count(), 2);
    }

    #[test]
    fn relative_resources_use_final_manifest_url_after_http_redirect() {
        let final_manifest_url = "https://cdn-final.example.net/redirected/live/index.m3u8";
        let result = TransientManifestRewriter::rewrite(
            "#EXTM3U\n#EXT-X-KEY:METHOD=AES-128,URI=\"keys/key.bin\"\n#EXT-X-MAP:URI=\"init/init.mp4\"\n#EXTINF:4.0,\nmedia/seg001.ts\n",
            final_manifest_url,
            &ProxySessionId("proxy-id".to_string()),
            b"secret",
            100,
            1_000,
        );

        let key_uri = "https://cdn-final.example.net/redirected/live/keys/key.bin";
        let map_uri = "https://cdn-final.example.net/redirected/live/init/init.mp4";
        let segment_uri = "https://cdn-final.example.net/redirected/live/media/seg001.ts";
        let expected_segment_id = build_transient_resource_id(segment_uri, b"secret");

        assert_eq!(result.resources.len(), 3);
        assert!(result.resources.iter().any(|resource| {
            resource.kind == TransientResourceKind::Key && resource.resolved_origin_uri == key_uri
        }));
        assert!(result.resources.iter().any(|resource| {
            resource.kind == TransientResourceKind::Map && resource.resolved_origin_uri == map_uri
        }));
        let segment = result
            .resources
            .iter()
            .find(|resource| resource.kind == TransientResourceKind::Segment)
            .expect("segment resource");
        assert_eq!(segment.resolved_origin_uri, segment_uri);
        assert_eq!(segment.id, expected_segment_id);
        assert!(result.body.contains(&format!("/r/{}.ts", expected_segment_id.0)));
    }

    #[test]
    fn local_file_references_are_dropped_from_transient_manifests() {
        let result = rewrite(
            "#EXTM3U\n#EXT-X-KEY:METHOD=SAMPLE-AES,URI=\"skd://drm.example.com\"\n#EXT-X-MAP:URI=\"file:///etc/passwd\"\n#EXTINF:4.0,\nfile:///etc/passwd\n#EXTINF:4.0,\nseg.ts\n",
        );

        let origin_uris: Vec<&str> = result.resources.iter().map(|r| r.resolved_origin_uri.as_str()).collect();
        assert_eq!(origin_uris, ["http://origin.example.com/live/final/seg.ts"]);
        let uri_lines = result.body.lines().filter(|line| line.contains("/r/")).count();
        assert_eq!(uri_lines, 1);
        assert!(!result.body.contains("file:"));
        assert!(!result.body.contains("#EXT-X-MAP"));
        assert!(result.body.contains("\n#EXT-X-KEY:METHOD=SAMPLE-AES,URI=\"skd://drm.example.com\"\n"));
    }

    #[test]
    fn same_relative_resource_on_different_final_hosts_uses_distinct_transient_ids() {
        let first = TransientManifestRewriter::rewrite(
            "#EXTM3U\n#EXTINF:4.0,\nseg.ts\n",
            "https://cdn-a.example.net/live/index.m3u8",
            &ProxySessionId("proxy-id".to_string()),
            b"secret",
            100,
            1_000,
        );
        let second = TransientManifestRewriter::rewrite(
            "#EXTM3U\n#EXTINF:4.0,\nseg.ts\n",
            "https://cdn-b.example.net/live/index.m3u8",
            &ProxySessionId("proxy-id".to_string()),
            b"secret",
            100,
            1_000,
        );

        let first_resource = first.resources.first().expect("first resource");
        let second_resource = second.resources.first().expect("second resource");

        assert_eq!(first_resource.resolved_origin_uri, "https://cdn-a.example.net/live/seg.ts");
        assert_eq!(second_resource.resolved_origin_uri, "https://cdn-b.example.net/live/seg.ts");
        assert_ne!(first_resource.id, second_resource.id);
    }

    #[test]
    fn handoff_boundary_sets_discontinuity_sequence_and_first_segment_discontinuity() {
        let result = rewrite_with_handoff(
            "#EXTM3U\n#EXT-X-DISCONTINUITY-SEQUENCE:7\n#EXT-X-MEDIA-SEQUENCE:10\n#EXTINF:4.0,\nseg.ts\n",
        );

        assert!(result.body.contains("#EXT-X-DISCONTINUITY-SEQUENCE:7\n"));
        assert!(result.body.contains("#EXT-X-DISCONTINUITY\n#EXTINF:4.0,\n"));
        assert_eq!(result.body.matches("#EXT-X-DISCONTINUITY\n").count(), 1);
    }

    #[test]
    fn handoff_boundary_does_not_duplicate_existing_first_segment_discontinuity() {
        let result = rewrite_with_handoff(
            "#EXTM3U\n#EXT-X-DISCONTINUITY-SEQUENCE:7\n#EXT-X-MEDIA-SEQUENCE:10\n#EXT-X-DISCONTINUITY\n#EXTINF:4.0,\nseg.ts\n",
        );

        assert!(result.body.contains("#EXT-X-DISCONTINUITY-SEQUENCE:7\n"));
        assert_eq!(result.body.matches("#EXT-X-DISCONTINUITY\n").count(), 1);
    }

    #[test]
    fn transient_provisioning_handoff_view_keeps_tail_gap_and_origin_head() {
        let previous = "#EXTM3U\n#EXT-X-VERSION:7\n#EXT-X-INDEPENDENT-SEGMENTS\n#EXT-X-TARGETDURATION:3\n#EXT-X-MEDIA-SEQUENCE:0\n#EXT-X-DISCONTINUITY-SEQUENCE:0\n#EXTINF:2.000,\n/hls/shared/live/proxy-id/__hls_access_lease_id__/000000.ts?pseq=0\n#EXTINF:2.000,\n/hls/shared/live/proxy-id/__hls_access_lease_id__/000001.ts?pseq=1\n#EXTINF:2.000,\n/hls/shared/live/proxy-id/__hls_access_lease_id__/000002.ts?pseq=2\n#EXTINF:2.000,\n/hls/shared/live/proxy-id/__hls_access_lease_id__/000003.ts?pseq=3\n";
        let rewritten_origin = rewrite_with_handoff(
            "#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXT-X-MEDIA-SEQUENCE:2455\n#EXTINF:0.64,\na.ts\n#EXTINF:1.92,\nb.ts\n#EXTINF:0.84,\nc.ts\n#EXTINF:1.08,\nd.ts\n#EXTINF:0.56,\ne.ts\n#EXTINF:1.36,\nf.ts\n",
        );

        let body = materialize_transient_provisioning_handoff_view(
            &rewritten_origin.body,
            Some(previous),
            HlsManifestWindowPolicy::ApplyLiveWindow,
            &strip_segments(2),
            2_000,
        )
        .expect("handoff view should render");

        assert!(body.contains("#EXT-X-MEDIA-SEQUENCE:2\n"));
        assert!(body.contains("#EXT-X-TARGETDURATION:2\n"));
        assert!(!body.contains("#EXT-X-TARGETDURATION:3\n"));
        assert!(body.contains("#EXT-X-DISCONTINUITY-SEQUENCE:0\n\n#EXTINF:2.000,"));
        assert_eq!(body.matches("#EXTINF:").count(), 6);
        assert!(body.contains("#EXTINF:2.000,\n/hls/shared/live/proxy-id/__hls_access_lease_id__/000002.ts?pseq=2"));
        assert!(body.contains(
            "\n#EXT-X-GAP\n#EXTINF:2.000,\n/hls/shared/live/proxy-id/__hls_access_lease_id__/000003.ts?pseq=3"
        ));
        assert!(body.contains("\n#EXT-X-DISCONTINUITY\n#EXTINF:1.92,"));
        let gap = body.find("\n#EXT-X-GAP\n").expect("gap tag");
        let discontinuity = body.find("\n#EXT-X-DISCONTINUITY\n#EXTINF:1.92,").expect("handoff discontinuity");
        assert!(gap < discontinuity);
    }

    #[test]
    fn encrypted_transient_handoff_keeps_origin_sequence_and_skips_clear_provisioning_splice() {
        let previous = "#EXTM3U\n#EXT-X-MEDIA-SEQUENCE:0\n#EXTINF:2,\n/hls/shared/live/proxy-id/__hls_access_lease_id__/000000.ts?pseq=0\n";
        for key_tag in ["#EXT-X-KEY:METHOD=AES-128,URI=\"key.bin\"", "#EXT-X-KEY:METHOD=SAMPLE-AES,URI=\"key.bin\""] {
            let origin =
                format!("#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXT-X-MEDIA-SEQUENCE:2455\n{key_tag}\n#EXTINF:4,\na.ts\n");
            let rewritten_origin = rewrite_with_handoff(&origin);

            let delivered = materialize_transient_provisioning_handoff_view(
                &rewritten_origin.body,
                Some(previous),
                HlsManifestWindowPolicy::ApplyLiveWindow,
                &strip_segments(2),
                2_000,
            )
            .unwrap_or_else(|| rewritten_origin.body.clone());

            assert!(delivered.contains("#EXT-X-MEDIA-SEQUENCE:2455\n"));
            assert!(!delivered.contains("000000.ts?pseq=0"));
            assert!(delivered.contains("#EXT-X-DISCONTINUITY\n#EXTINF:4,"));
        }
    }

    #[test]
    fn playlist_type_policy_skips_provisioning_handoff_window() {
        let previous = "#EXTM3U\n#EXT-X-MEDIA-SEQUENCE:0\n#EXTINF:2,\n/hls/shared/live/proxy-id/__hls_access_lease_id__/000000.ts?pseq=0\n";
        let origin = "#EXTM3U\n#EXT-X-PLAYLIST-TYPE:EVENT\n#EXT-X-TARGETDURATION:4\n#EXT-X-MEDIA-SEQUENCE:100\n#EXTINF:4,\n100.ts\n#EXTINF:4,\n101.ts\n#EXTINF:4,\n102.ts\n#EXTINF:4,\n103.ts\n#EXTINF:4,\n104.ts\n#EXTINF:4,\n105.ts\n#EXTINF:4,\n106.ts\n#EXTINF:4,\n107.ts\n";
        let rewritten_origin = rewrite_with_handoff(origin);

        let delivered = materialize_transient_provisioning_handoff_view(
            &rewritten_origin.body,
            Some(previous),
            HlsManifestWindowPolicy::PreserveFullManifest,
            &strip_segments(5),
            2_000,
        )
        .unwrap_or_else(|| rewritten_origin.body.clone());

        assert_eq!(delivered.matches("#EXTINF:").count(), 8);
        assert!(delivered.contains("#EXT-X-PLAYLIST-TYPE:EVENT"));
        assert!(!delivered.contains("000000.ts?pseq=0"));
        assert_eq!(rewritten_origin.resources.len(), 8);
        for resource in &rewritten_origin.resources {
            assert!(delivered.contains(&resource.id.0));
        }
    }

    #[test]
    fn endlist_only_policy_skips_provisioning_handoff_window() {
        let previous = "#EXTM3U\n#EXT-X-MEDIA-SEQUENCE:0\n#EXTINF:2,\n/hls/shared/live/proxy-id/__hls_access_lease_id__/000000.ts?pseq=0\n";
        let origin = "#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXT-X-MEDIA-SEQUENCE:100\n#EXTINF:4,\n100.ts\n#EXTINF:4,\n101.ts\n#EXTINF:4,\n102.ts\n#EXTINF:4,\n103.ts\n#EXTINF:4,\n104.ts\n#EXTINF:4,\n105.ts\n#EXTINF:4,\n106.ts\n#EXTINF:4,\n107.ts\n#EXT-X-ENDLIST\n";
        let window_policy = parse_manifest_semantics(origin).window_policy();
        assert_eq!(window_policy, HlsManifestWindowPolicy::PreserveFullManifest);
        let rewritten_origin = rewrite_with_handoff(origin);

        let delivered = materialize_transient_provisioning_handoff_view(
            &rewritten_origin.body,
            Some(previous),
            window_policy,
            &strip_segments(5),
            2_000,
        )
        .unwrap_or_else(|| rewritten_origin.body.clone());

        assert_eq!(delivered.matches("#EXTINF:").count(), 8);
        assert!(delivered.contains("#EXT-X-ENDLIST"));
        assert!(!delivered.contains("000000.ts?pseq=0"));
        assert_eq!(rewritten_origin.resources.len(), 8);
        for resource in &rewritten_origin.resources {
            assert!(delivered.contains(&resource.id.0));
        }
    }

    #[test]
    fn transient_discontinuity_sequence_is_kept_after_handoff() {
        let body = apply_transient_discontinuity_sequence(
            "#EXTM3U\n#EXT-X-VERSION:3\n#EXT-X-MEDIA-SEQUENCE:6560\n#EXT-X-TARGETDURATION:12\n#EXTINF:9.6,\na.ts\n",
            1,
        );

        assert_eq!(transient_discontinuity_sequence(&body), Some(1));
        assert!(body.contains("#EXT-X-MEDIA-SEQUENCE:6560\n#EXT-X-DISCONTINUITY-SEQUENCE:1\n"));
    }

    fn strip_segments(value: u64) -> StripConfig { StripConfig { mode: HlsStripMode::Segments, value } }
}
