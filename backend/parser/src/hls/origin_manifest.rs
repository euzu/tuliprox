#![allow(dead_code)]

use super::rewrite_hls_url;
use shared::utils::CONSTANTS;
use std::{borrow::Cow, collections::HashMap, fmt};

/// Result of parsing an origin media playlist for the live HLS cache proxy.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OriginManifestParseOutcome {
    Normal(ParsedOriginManifest),
    TransientPassthrough { reason: OriginManifestTransientReason },
}

/// Reason why an origin manifest cannot enter the normal cache timeline.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OriginManifestTransientReason {
    ExtXKey,
    UnsupportedTag { tag: String },
    ParserUnsupportedFeature { feature: String },
}

/// Declared lifecycle type of an HLS media playlist.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HlsPlaylistType {
    Event,
    Vod,
}

/// Effective lifecycle of an HLS media playlist.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HlsManifestLifecycle {
    Rolling,
    Finalized,
}

impl HlsManifestLifecycle {
    pub const fn as_log_value(self) -> &'static str {
        match self {
            Self::Rolling => "rolling",
            Self::Finalized => "finalized",
        }
    }

    pub const fn is_finalized(self) -> bool { matches!(self, Self::Finalized) }
}

/// Whether Shared HLS may apply its rolling live-window transformations to a manifest.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum HlsManifestWindowPolicy {
    #[default]
    ApplyLiveWindow,
    PreserveFullManifest,
}

impl HlsManifestWindowPolicy {
    pub const fn preserves_full_manifest(self) -> bool { matches!(self, Self::PreserveFullManifest) }
}

/// Lifecycle tags parsed independently from normal live-timeline support.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ParsedManifestSemantics {
    pub playlist_type: Option<HlsPlaylistType>,
    pub playlist_type_tag_present: bool,
    pub end_list: bool,
}

impl ParsedManifestSemantics {
    pub const fn lifecycle(self) -> HlsManifestLifecycle {
        if self.end_list || matches!(self.playlist_type, Some(HlsPlaylistType::Vod)) {
            HlsManifestLifecycle::Finalized
        } else {
            HlsManifestLifecycle::Rolling
        }
    }

    /// Keeps finalized or explicitly typed playlists out of rolling window and stripping policies.
    ///
    /// Presence is intentionally independent from value validation: an unknown declaration must not make Shared HLS
    /// shorten a manifest that the origin explicitly marked with `EXT-X-PLAYLIST-TYPE`.
    pub const fn window_policy(self) -> HlsManifestWindowPolicy {
        if self.lifecycle().is_finalized() || self.playlist_type_tag_present {
            HlsManifestWindowPolicy::PreserveFullManifest
        } else {
            HlsManifestWindowPolicy::ApplyLiveWindow
        }
    }
}

/// Strictly supported segment encryption for the normal cache timeline.
///
/// The origin URI is volatile fetch metadata and is never rendered. The opaque proxy resource fields are filled by
/// the HLS runtime immediately before a timeline preview or commit.
#[derive(Clone, PartialEq, Eq)]
pub struct ParsedOriginEncryption {
    pub resolved_origin_uri: String,
    pub iv: Option<String>,
    pub key_format: Option<String>,
    pub key_format_versions: Option<String>,
    pub proxy_resource_id: Option<String>,
    pub proxy_resource_extension: Option<String>,
}

impl fmt::Debug for ParsedOriginEncryption {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ParsedOriginEncryption")
            .field("resolved_origin_uri", &"<redacted>")
            .field("iv", &self.iv)
            .field("key_format", &self.key_format)
            .field("key_format_versions", &self.key_format_versions)
            .field("proxy_resource_id", &self.proxy_resource_id)
            .field("proxy_resource_extension", &self.proxy_resource_extension)
            .finish()
    }
}

/// Parsed normal-timeline view of a live HLS origin media playlist.
#[derive(Clone, PartialEq, Eq)]
pub struct ParsedOriginManifest {
    pub origin_manifest_sequence: u64,
    pub origin_manifest_segment_cnt: usize,
    pub version: Option<u16>,
    pub target_duration: Option<u32>,
    pub discontinuity_sequence: Option<u64>,
    pub independent_segments: bool,
    /// Parsed MAP fetch references before proxy MAP ID assignment.
    pub maps: Vec<ParsedOriginMap>,
    /// Parsed segment fetch references before proxy sequence mapping.
    pub segments: Vec<ParsedOriginSegment>,
}

/// Timing values parsed from HLS manifest attributes used for origin refresh debounce.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ParsedManifestTiming {
    pub target_duration_ms: Option<u64>,
    pub last_segment_duration_ms: Option<u64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ParsedManifestValiditySource {
    ExtInfSum,
    TargetDuration,
    Fallback,
}

/// Parsed validity window for a committed HLS manifest.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ParsedManifestValidity {
    pub playlist_duration_ms: u64,
    pub segment_count: usize,
    pub source: ParsedManifestValiditySource,
}

/// Lightweight timeline markers used to validate transient passthrough manifests
/// without applying normal timeline parsing or URI normalization.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ParsedOriginManifestTimeline {
    pub origin_manifest_sequence: u64,
    pub origin_manifest_segment_cnt: usize,
}

impl ParsedOriginManifestTimeline {
    pub fn origin_highwater(self) -> Option<u64> {
        let segment_count = u64::try_from(self.origin_manifest_segment_cnt).ok()?;
        if segment_count == 0 {
            return None;
        }
        self.origin_manifest_sequence.checked_add(segment_count.saturating_sub(1))
    }
}

impl fmt::Debug for ParsedOriginManifest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ParsedOriginManifest")
            .field("origin_manifest_sequence", &self.origin_manifest_sequence)
            .field("origin_manifest_segment_cnt", &self.origin_manifest_segment_cnt)
            .field("version", &self.version)
            .field("target_duration", &self.target_duration)
            .field("discontinuity_sequence", &self.discontinuity_sequence)
            .field("independent_segments", &self.independent_segments)
            .field("maps_len", &self.maps.len())
            .field("segments_len", &self.segments.len())
            .finish()
    }
}

/// Parsed origin segment metadata before proxy sequence mapping and rendering.
#[derive(Clone, PartialEq, Eq)]
pub struct ParsedOriginSegment {
    pub origin_seq: u64,
    pub duration_ms: u64,
    /// Concrete absolute segment fetch URL resolved against the final manifest URL after redirects.
    ///
    /// This may intentionally contain a provider mirror, redirect target, or CDN host. It is request-local fetch
    /// metadata, not HLS session identity, account binding, or provider-failover state.
    pub resolved_origin_url: String,
    pub discontinuity_before: bool,
    pub program_date_time: Option<String>,
    pub daterange_tags_before: Vec<String>,
    pub origin_byte_range: Option<ParsedByteRange>,
    pub map_ref: Option<usize>,
    pub encryption: Option<ParsedOriginEncryption>,
}

impl fmt::Debug for ParsedOriginSegment {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ParsedOriginSegment")
            .field("origin_seq", &self.origin_seq)
            .field("duration_ms", &self.duration_ms)
            .field("resolved_origin_url", &"<redacted>")
            .field("discontinuity_before", &self.discontinuity_before)
            .field("program_date_time", &self.program_date_time)
            .field("daterange_tags_before", &self.daterange_tags_before)
            .field("origin_byte_range", &self.origin_byte_range)
            .field("map_ref", &self.map_ref)
            .field("encryption", &self.encryption)
            .finish()
    }
}

/// Parsed origin MAP metadata before proxy MAP ID assignment and rendering.
#[derive(Clone, PartialEq, Eq)]
pub struct ParsedOriginMap {
    pub map_id: usize,
    /// Concrete absolute MAP URI resolved against the final manifest URL after
    /// redirects. It is a fetch URI, not a provider-failover identity.
    pub resolved_origin_uri: String,
    pub byte_range: Option<ParsedByteRange>,
}

impl fmt::Debug for ParsedOriginMap {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ParsedOriginMap")
            .field("map_id", &self.map_id)
            .field("resolved_origin_uri", &"<redacted>")
            .field("byte_range", &self.byte_range)
            .finish()
    }
}

/// Absolute origin byte range normalized from an `EXT-X-BYTERANGE` tag.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ParsedByteRange {
    pub length: u64,
    pub offset: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PendingByteRange {
    WithOffset(ParsedByteRange),
    WithoutOffset(u64),
}

pub fn parse_origin_media_manifest(body: &str, final_manifest_url: &str) -> OriginManifestParseOutcome {
    match parse_origin_media_manifest_result(body, final_manifest_url) {
        Ok(manifest) => OriginManifestParseOutcome::Normal(manifest),
        Err(reason) => OriginManifestParseOutcome::TransientPassthrough { reason },
    }
}

pub fn parse_origin_manifest_timeline(
    body: &str,
) -> Result<ParsedOriginManifestTimeline, OriginManifestTransientReason> {
    let mut seen_extm3u = false;
    let mut media_sequence = None;
    let mut pending_extinf = false;
    let mut segment_count = 0_usize;

    for line in body.lines().map(str::trim).filter(|line| !line.is_empty()) {
        if line.starts_with('#') {
            let tag = tag_name(line);
            match tag {
                "#EXTM3U" => seen_extm3u = true,
                "#EXT-X-MEDIA-SEQUENCE" => {
                    media_sequence = Some(parse_tag_value(line, tag)?.parse_numeric("invalid_media_sequence")?);
                }
                "#EXTINF" => pending_extinf = true,
                _ => {}
            }
            continue;
        }

        if !pending_extinf {
            return Err(parser_feature("segment_uri_without_extinf"));
        }
        pending_extinf = false;
        segment_count = segment_count.saturating_add(1);
    }

    if !seen_extm3u {
        return Err(parser_feature("missing_extm3u"));
    }
    if pending_extinf {
        return Err(parser_feature("extinf_without_segment_uri"));
    }

    Ok(ParsedOriginManifestTimeline {
        origin_manifest_sequence: media_sequence.unwrap_or(0),
        origin_manifest_segment_cnt: segment_count,
    })
}

/// Scans the media playlist once for the tags that define rolling versus finalized lifecycle semantics.
pub fn parse_manifest_semantics(body: &str) -> ParsedManifestSemantics {
    let mut semantics = ParsedManifestSemantics::default();
    for line in body.lines().map(str::trim).filter(|line| !line.is_empty()) {
        match tag_name(line) {
            "#EXT-X-PLAYLIST-TYPE" => {
                semantics.playlist_type_tag_present = true;
                semantics.playlist_type = line.strip_prefix("#EXT-X-PLAYLIST-TYPE:").map(str::trim).and_then(|value| {
                    if value.eq_ignore_ascii_case("EVENT") {
                        Some(HlsPlaylistType::Event)
                    } else if value.eq_ignore_ascii_case("VOD") {
                        Some(HlsPlaylistType::Vod)
                    } else {
                        None
                    }
                });
            }
            "#EXT-X-ENDLIST" if line == "#EXT-X-ENDLIST" => semantics.end_list = true,
            _ => {}
        }
    }
    semantics
}

pub fn parse_manifest_timing(body: &str) -> ParsedManifestTiming {
    let mut timing = ParsedManifestTiming::default();
    for line in body.lines().map(str::trim).filter(|line| !line.is_empty()) {
        if let Some(value) = line.strip_prefix("#EXT-X-TARGETDURATION:") {
            if let Ok(duration) = value.trim().parse::<u64>() {
                timing.target_duration_ms = Some(duration.saturating_mul(1_000));
            }
        } else if let Some(value) = line.strip_prefix("#EXTINF:").and_then(parse_extinf_duration_millis) {
            timing.last_segment_duration_ms = Some(value);
        }
    }
    timing
}

pub fn parse_manifest_validity(body: &str) -> Option<ParsedManifestValidity> {
    let mut target_duration_ms = None;
    let mut pending_extinf_duration_ms = None;
    let mut segment_count = 0_usize;
    let mut extinf_sum_ms = 0_u64;
    let mut extinf_duration_count = 0_usize;

    for line in body.lines().map(str::trim).filter(|line| !line.is_empty()) {
        if let Some(value) = line.strip_prefix("#EXT-X-TARGETDURATION:") {
            if let Ok(duration) = value.trim().parse::<u64>() {
                target_duration_ms = Some(duration.saturating_mul(1_000));
            }
            continue;
        }

        if let Some(value) = line.strip_prefix("#EXTINF:").and_then(parse_extinf_duration_millis) {
            pending_extinf_duration_ms = Some(value);
            continue;
        }

        if line.starts_with('#') {
            continue;
        }

        segment_count = segment_count.saturating_add(1);
        if let Some(duration_ms) = pending_extinf_duration_ms.take() {
            extinf_sum_ms = extinf_sum_ms.saturating_add(duration_ms);
            extinf_duration_count = extinf_duration_count.saturating_add(1);
        }
    }

    if segment_count == 0 {
        return None;
    }

    if extinf_duration_count == segment_count && extinf_sum_ms > 0 {
        return Some(ParsedManifestValidity {
            playlist_duration_ms: extinf_sum_ms,
            segment_count,
            source: ParsedManifestValiditySource::ExtInfSum,
        });
    }

    if let Some(target_duration_ms) = target_duration_ms {
        return Some(ParsedManifestValidity {
            playlist_duration_ms: target_duration_ms.saturating_mul(u64::try_from(segment_count).ok()?),
            segment_count,
            source: ParsedManifestValiditySource::TargetDuration,
        });
    }

    Some(ParsedManifestValidity {
        playlist_duration_ms: 15_000_u64.saturating_mul(u64::try_from(segment_count).ok()?),
        segment_count,
        source: ParsedManifestValiditySource::Fallback,
    })
}

fn parse_extinf_duration_millis(value: &str) -> Option<u64> {
    let duration = value.split(',').next()?.trim();
    let (seconds, fraction) = duration.split_once('.').unwrap_or((duration, ""));
    let seconds = seconds.parse::<u64>().ok()?;
    let millis = fraction.chars().take(3).try_fold((0_u64, 0_u32), |(value, digits), digit| {
        digit.to_digit(10).map(|digit| (value.saturating_mul(10).saturating_add(u64::from(digit)), digits + 1))
    })?;
    let millis = millis.0.saturating_mul(10_u64.saturating_pow(3_u32.saturating_sub(millis.1)));
    Some(seconds.saturating_mul(1_000).saturating_add(millis))
}

fn parse_origin_media_manifest_result(
    body: &str,
    final_manifest_url: &str,
) -> Result<ParsedOriginManifest, OriginManifestTransientReason> {
    let mut parser = OriginManifestParser::new(final_manifest_url);
    for line in body.lines().map(str::trim).filter(|line| !line.is_empty()) {
        parser.parse_line(line)?;
    }
    parser.finish()
}

struct OriginManifestParser<'a> {
    final_manifest_url: &'a str,
    seen_extm3u: bool,
    version: Option<u16>,
    target_duration: Option<u32>,
    media_sequence: Option<u64>,
    discontinuity_sequence: Option<u64>,
    independent_segments: bool,
    pending_extinf_duration_ms: Option<u64>,
    pending_discontinuity: bool,
    pending_program_date_time: Option<String>,
    pending_daterange_tags: Vec<String>,
    pending_byte_range: Option<PendingByteRange>,
    current_map_ref: Option<usize>,
    current_encryption: Option<ParsedOriginEncryption>,
    maps: Vec<ParsedOriginMap>,
    segments_without_seq: Vec<ParsedOriginSegment>,
    next_byte_range_offset_by_uri: HashMap<String, u64>,
}

impl<'a> OriginManifestParser<'a> {
    fn new(final_manifest_url: &'a str) -> Self {
        Self {
            final_manifest_url,
            seen_extm3u: false,
            version: None,
            target_duration: None,
            media_sequence: None,
            discontinuity_sequence: None,
            independent_segments: false,
            pending_extinf_duration_ms: None,
            pending_discontinuity: false,
            pending_program_date_time: None,
            pending_daterange_tags: Vec::new(),
            pending_byte_range: None,
            current_map_ref: None,
            current_encryption: None,
            maps: Vec::new(),
            segments_without_seq: Vec::new(),
            next_byte_range_offset_by_uri: HashMap::new(),
        }
    }

    fn parse_line(&mut self, line: &str) -> Result<(), OriginManifestTransientReason> {
        if line.starts_with('#') {
            return self.parse_tag_line(line);
        }
        self.parse_segment_uri(line)
    }

    fn parse_tag_line(&mut self, line: &str) -> Result<(), OriginManifestTransientReason> {
        if !line.starts_with("#EXT") {
            return Ok(());
        }
        let tag = tag_name(line);
        if !is_allowed_normal_timeline_tag(tag) {
            return Err(OriginManifestTransientReason::UnsupportedTag { tag: tag.to_string() });
        }

        match tag {
            "#EXTM3U" => self.seen_extm3u = true,
            "#EXT-X-VERSION" => self.version = Some(parse_tag_value(line, tag)?.parse_numeric("invalid_version")?),
            "#EXT-X-TARGETDURATION" => {
                self.target_duration = Some(parse_tag_value(line, tag)?.parse_numeric("invalid_target_duration")?);
            }
            "#EXT-X-MEDIA-SEQUENCE" => {
                self.media_sequence = Some(parse_tag_value(line, tag)?.parse_numeric("invalid_media_sequence")?);
            }
            "#EXTINF" => self.pending_extinf_duration_ms = Some(parse_extinf_duration_ms(line)?),
            "#EXT-X-DISCONTINUITY" => self.pending_discontinuity = true,
            "#EXT-X-DISCONTINUITY-SEQUENCE" => {
                self.discontinuity_sequence =
                    Some(parse_tag_value(line, tag)?.parse_numeric("invalid_discontinuity_sequence")?);
            }
            "#EXT-X-MAP" => self.current_map_ref = Some(self.parse_map(line)?),
            "#EXT-X-KEY" => self.current_encryption = self.parse_key(line)?,
            "#EXT-X-BYTERANGE" => self.pending_byte_range = Some(parse_byterange_tag(line)?),
            "#EXT-X-PROGRAM-DATE-TIME" => {
                self.pending_program_date_time = Some(parse_tag_value(line, tag)?.to_string());
            }
            "#EXT-X-DATERANGE" => self.pending_daterange_tags.push(line.to_string()),
            "#EXT-X-INDEPENDENT-SEGMENTS" => self.independent_segments = true,
            _ => {}
        }
        Ok(())
    }

    fn parse_key(&self, line: &str) -> Result<Option<ParsedOriginEncryption>, OriginManifestTransientReason> {
        let attributes =
            parse_attribute_list(parse_tag_value(line, "#EXT-X-KEY")?).ok_or(OriginManifestTransientReason::ExtXKey)?;
        let method = attributes.get("METHOD").map(String::as_str).ok_or(OriginManifestTransientReason::ExtXKey)?;
        if method.eq_ignore_ascii_case("NONE") {
            return (attributes.len() == 1).then_some(None).ok_or(OriginManifestTransientReason::ExtXKey);
        }
        if !method.eq_ignore_ascii_case("AES-128")
            || attributes
                .keys()
                .any(|name| !matches!(name.as_str(), "METHOD" | "URI" | "IV" | "KEYFORMAT" | "KEYFORMATVERSIONS"))
        {
            return Err(OriginManifestTransientReason::ExtXKey);
        }
        let uri =
            attributes.get("URI").filter(|uri| valid_key_uri(uri)).ok_or(OriginManifestTransientReason::ExtXKey)?;
        let iv = attributes.get("IV").cloned();
        if iv.as_deref().is_some_and(|value| !valid_aes_iv(value)) {
            return Err(OriginManifestTransientReason::ExtXKey);
        }
        let key_format = attributes.get("KEYFORMAT").cloned();
        if key_format.as_deref().is_some_and(|value| !value.eq_ignore_ascii_case("identity")) {
            return Err(OriginManifestTransientReason::ExtXKey);
        }
        let key_format_versions = attributes.get("KEYFORMATVERSIONS").cloned();
        if key_format_versions.as_deref().is_some_and(|value| value != "1")
            || (key_format_versions.is_some() && key_format.is_none())
        {
            return Err(OriginManifestTransientReason::ExtXKey);
        }
        Ok(Some(ParsedOriginEncryption {
            resolved_origin_uri: resolve_uri(self.final_manifest_url, uri)?,
            iv,
            key_format,
            key_format_versions,
            proxy_resource_id: None,
            proxy_resource_extension: None,
        }))
    }

    fn parse_map(&mut self, line: &str) -> Result<usize, OriginManifestTransientReason> {
        let Some(captures) = CONSTANTS.re_hls_uri.captures(line) else {
            return Err(parser_feature("map_without_uri"));
        };
        let Some(uri) = captures.get(1).map(|m| m.as_str()) else {
            return Err(parser_feature("map_without_uri"));
        };

        let resolved_origin_uri = resolve_uri(self.final_manifest_url, uri)?;
        let byte_range = parse_attribute(line, "BYTERANGE").map(parse_map_byterange).transpose()?;
        let map_id = self.maps.len();
        self.maps.push(ParsedOriginMap { map_id, resolved_origin_uri, byte_range });
        Ok(map_id)
    }

    fn parse_segment_uri(&mut self, line: &str) -> Result<(), OriginManifestTransientReason> {
        let Some(duration_ms) = self.pending_extinf_duration_ms.take() else {
            return Err(parser_feature("segment_uri_without_extinf"));
        };
        let resolved_origin_url = resolve_uri(self.final_manifest_url, line)?;
        let origin_byte_range = self.resolve_pending_byte_range(&resolved_origin_url)?;
        self.segments_without_seq.push(ParsedOriginSegment {
            origin_seq: 0,
            duration_ms,
            resolved_origin_url,
            discontinuity_before: std::mem::take(&mut self.pending_discontinuity),
            program_date_time: self.pending_program_date_time.take(),
            daterange_tags_before: std::mem::take(&mut self.pending_daterange_tags),
            origin_byte_range,
            map_ref: self.current_map_ref,
            encryption: self.current_encryption.clone(),
        });
        Ok(())
    }

    fn resolve_pending_byte_range(
        &mut self,
        resolved_origin_url: &str,
    ) -> Result<Option<ParsedByteRange>, OriginManifestTransientReason> {
        let Some(pending) = self.pending_byte_range.take() else {
            return Ok(None);
        };
        let byte_range = match pending {
            PendingByteRange::WithOffset(byte_range) => byte_range,
            PendingByteRange::WithoutOffset(length) => {
                let Some(offset) = self.next_byte_range_offset_by_uri.get(resolved_origin_url).copied() else {
                    return Err(parser_feature("byterange_without_resolvable_offset"));
                };
                ParsedByteRange { length, offset }
            }
        };
        self.next_byte_range_offset_by_uri.insert(
            resolved_origin_url.to_string(),
            byte_range
                .offset
                .checked_add(byte_range.length)
                .ok_or_else(|| parser_feature("byterange_offset_overflow"))?,
        );
        Ok(Some(byte_range))
    }

    fn finish(mut self) -> Result<ParsedOriginManifest, OriginManifestTransientReason> {
        if !self.seen_extm3u {
            return Err(parser_feature("missing_extm3u"));
        }
        if self.pending_extinf_duration_ms.is_some() {
            return Err(parser_feature("extinf_without_segment_uri"));
        }

        let origin_manifest_sequence = self.media_sequence.unwrap_or(0);
        for (idx, segment) in self.segments_without_seq.iter_mut().enumerate() {
            segment.origin_seq = origin_manifest_sequence
                .checked_add(u64::try_from(idx).map_err(|_| parser_feature("too_many_segments"))?)
                .ok_or_else(|| parser_feature("origin_sequence_overflow"))?;
        }

        Ok(ParsedOriginManifest {
            origin_manifest_sequence,
            origin_manifest_segment_cnt: self.segments_without_seq.len(),
            version: self.version,
            target_duration: self.target_duration,
            discontinuity_sequence: self.discontinuity_sequence,
            independent_segments: self.independent_segments,
            maps: self.maps,
            segments: self.segments_without_seq,
        })
    }
}

trait ParseNumericTag {
    fn parse_numeric<T>(&self, feature: &'static str) -> Result<T, OriginManifestTransientReason>
    where
        T: std::str::FromStr;
}

impl ParseNumericTag for str {
    fn parse_numeric<T>(&self, feature: &'static str) -> Result<T, OriginManifestTransientReason>
    where
        T: std::str::FromStr,
    {
        self.trim().parse().map_err(|_| parser_feature(feature))
    }
}

fn tag_name(line: &str) -> &str { line.split_once(':').map_or(line, |(tag, _)| tag) }

fn is_allowed_normal_timeline_tag(tag: &str) -> bool {
    matches!(
        tag,
        "#EXTM3U"
            | "#EXT-X-VERSION"
            | "#EXT-X-TARGETDURATION"
            | "#EXT-X-MEDIA-SEQUENCE"
            | "#EXTINF"
            | "#EXT-X-DISCONTINUITY"
            | "#EXT-X-DISCONTINUITY-SEQUENCE"
            | "#EXT-X-MAP"
            | "#EXT-X-KEY"
            | "#EXT-X-BYTERANGE"
            | "#EXT-X-PROGRAM-DATE-TIME"
            | "#EXT-X-DATERANGE"
            | "#EXT-X-INDEPENDENT-SEGMENTS"
            | "#EXT-X-ALLOW-CACHE"
    )
}

pub fn parse_attribute_list(value: &str) -> Option<HashMap<String, String>> {
    let mut attributes = HashMap::new();
    let mut start = 0_usize;
    let mut quoted = false;
    for (index, byte) in value.bytes().enumerate() {
        match byte {
            b'\"' => quoted = !quoted,
            b',' if !quoted => {
                parse_attribute_part(&value[start..index], &mut attributes)?;
                start = index.saturating_add(1);
            }
            byte if byte.is_ascii_control() => return None,
            _ => {}
        }
    }
    if quoted {
        return None;
    }
    parse_attribute_part(&value[start..], &mut attributes)?;
    Some(attributes)
}

fn parse_attribute_part(part: &str, attributes: &mut HashMap<String, String>) -> Option<()> {
    let (name, raw_value) = part.trim().split_once('=')?;
    let name = name.trim();
    if name.is_empty() || !name.bytes().all(|byte| byte.is_ascii_uppercase() || byte == b'-') {
        return None;
    }
    let raw_value = raw_value.trim();
    let value = if raw_value.starts_with('"') || raw_value.ends_with('"') {
        raw_value.strip_prefix('"')?.strip_suffix('"')?
    } else {
        raw_value
    };
    if value.is_empty() || value.contains('"') || attributes.insert(name.to_string(), value.to_string()).is_some() {
        return None;
    }
    Some(())
}

fn valid_key_uri(uri: &str) -> bool {
    !uri.is_empty() && uri.bytes().all(|byte| !byte.is_ascii_control() && byte != b'"')
}

fn valid_aes_iv(iv: &str) -> bool {
    iv.strip_prefix("0x")
        .or_else(|| iv.strip_prefix("0X"))
        .is_some_and(|value| value.len() == 32 && value.bytes().all(|byte| byte.is_ascii_hexdigit()))
}

fn parse_tag_value<'a>(line: &'a str, tag: &str) -> Result<&'a str, OriginManifestTransientReason> {
    line.strip_prefix(tag)
        .and_then(|value| value.strip_prefix(':'))
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| parser_feature("missing_tag_value"))
}

fn parse_extinf_duration_ms(line: &str) -> Result<u64, OriginManifestTransientReason> {
    let value = parse_tag_value(line, "#EXTINF")?
        .split_once(',')
        .map_or_else(|| parse_tag_value(line, "#EXTINF").unwrap_or_default(), |(duration, _)| duration)
        .trim();
    parse_decimal_seconds_to_ms(value).ok_or_else(|| parser_feature("invalid_extinf"))
}

fn parse_decimal_seconds_to_ms(value: &str) -> Option<u64> {
    let (whole, fraction) = value.split_once('.').unwrap_or((value, ""));
    if whole.is_empty() || !whole.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    let whole_ms = whole.parse::<u64>().ok()?.checked_mul(1_000)?;
    let mut fraction_ms = 0_u64;
    let mut multiplier = 100_u64;
    for byte in fraction.bytes().take(3) {
        if !byte.is_ascii_digit() {
            return None;
        }
        fraction_ms = fraction_ms.checked_add(u64::from(byte - b'0').checked_mul(multiplier)?)?;
        multiplier /= 10;
    }
    if fraction.bytes().skip(3).any(|byte| !byte.is_ascii_digit()) {
        return None;
    }
    whole_ms.checked_add(fraction_ms)
}

fn parse_byterange_tag(line: &str) -> Result<PendingByteRange, OriginManifestTransientReason> {
    parse_byterange_value(parse_tag_value(line, "#EXT-X-BYTERANGE")?)
}

fn parse_map_byterange(value: &str) -> Result<ParsedByteRange, OriginManifestTransientReason> {
    match parse_byterange_value(value)? {
        PendingByteRange::WithOffset(byte_range) => Ok(byte_range),
        PendingByteRange::WithoutOffset(_) => Err(parser_feature("map_byterange_without_offset")),
    }
}

fn parse_byterange_value(value: &str) -> Result<PendingByteRange, OriginManifestTransientReason> {
    let trimmed = value.trim().trim_matches('"');
    if let Some((length, offset)) = trimmed.split_once('@') {
        return Ok(PendingByteRange::WithOffset(ParsedByteRange {
            length: length.parse_numeric("invalid_byterange_length")?,
            offset: offset.parse_numeric("invalid_byterange_offset")?,
        }));
    }
    Ok(PendingByteRange::WithoutOffset(trimmed.parse_numeric("invalid_byterange_length")?))
}

fn parse_attribute<'a>(line: &'a str, name: &str) -> Option<&'a str> {
    line.split_once(':')?
        .1
        .split(',')
        .filter_map(|part| part.split_once('='))
        .find_map(|(key, value)| (key.trim() == name).then(|| value.trim()))
}

fn resolve_uri(base: &str, reference: &str) -> Result<String, OriginManifestTransientReason> {
    rewrite_hls_url(base, reference).map(Cow::into_owned).ok_or_else(|| parser_feature("unsupported_uri_scheme"))
}

fn parser_feature(feature: &str) -> OriginManifestTransientReason {
    OriginManifestTransientReason::ParserUnsupportedFeature { feature: feature.to_string() }
}

#[cfg(test)]
mod tests {
    use super::{
        parse_manifest_semantics, parse_manifest_timing, parse_manifest_validity, parse_origin_manifest_timeline,
        parse_origin_media_manifest, HlsManifestLifecycle, HlsManifestWindowPolicy, HlsPlaylistType,
        OriginManifestParseOutcome, OriginManifestTransientReason, ParsedByteRange, ParsedManifestValiditySource,
    };

    const BASE_URL: &str = "http://origin.example.com/live/final/index.m3u8";

    fn normal_manifest(body: &str) -> super::ParsedOriginManifest {
        match parse_origin_media_manifest(body, BASE_URL) {
            OriginManifestParseOutcome::Normal(manifest) => manifest,
            OriginManifestParseOutcome::TransientPassthrough { reason } => {
                panic!("expected normal manifest: {reason:?}")
            }
        }
    }

    #[test]
    fn missing_media_sequence_defaults_to_zero() {
        let manifest = normal_manifest("#EXTM3U\n#EXTINF:4.0,\nseg001.ts\n");

        assert_eq!(manifest.origin_manifest_sequence, 0);
        assert_eq!(manifest.segments[0].origin_seq, 0);
    }

    #[test]
    fn local_file_segment_never_enters_the_normal_timeline() {
        assert_eq!(
            parse_origin_media_manifest("#EXTM3U\n#EXTINF:4,\nfile:///etc/passwd\n", BASE_URL),
            OriginManifestParseOutcome::TransientPassthrough {
                reason: OriginManifestTransientReason::ParserUnsupportedFeature {
                    feature: "unsupported_uri_scheme".to_string()
                }
            }
        );
    }

    #[test]
    fn present_media_sequence_is_used() {
        let manifest = normal_manifest("#EXTM3U\n#EXT-X-MEDIA-SEQUENCE:322\n#EXTINF:4.0,\nseg001.ts\n");

        assert_eq!(manifest.origin_manifest_sequence, 322);
        assert_eq!(manifest.segments[0].origin_seq, 322);
    }

    #[test]
    fn timeline_markers_parse_media_sequence_through_transient_tags() {
        let timeline = parse_origin_manifest_timeline(
            "#EXTM3U\n#EXT-X-MEDIA-SEQUENCE:226\n#EXT-X-KEY:METHOD=AES-128,URI=\"key.bin\"\n#EXTINF:4.0,\nseg001.ts\n#EXTINF:4.0,\nseg002.ts\n",
        )
        .expect("timeline markers parse");

        assert_eq!(timeline.origin_manifest_sequence, 226);
        assert_eq!(timeline.origin_manifest_segment_cnt, 2);
        assert_eq!(timeline.origin_highwater(), Some(227));
    }

    #[test]
    fn timeline_markers_default_missing_media_sequence_to_zero() {
        let timeline = parse_origin_manifest_timeline(
            "#EXTM3U\n#EXT-X-KEY:METHOD=AES-128,URI=\"key.bin\"\n#EXTINF:4.0,\nseg.ts\n",
        )
        .expect("timeline markers parse");

        assert_eq!(timeline.origin_manifest_sequence, 0);
        assert_eq!(timeline.origin_manifest_segment_cnt, 1);
    }

    #[test]
    fn extinf_and_segment_uri_create_segment_model() {
        let manifest = normal_manifest("#EXTM3U\n#EXTINF:4.567,\nmedia/seg001.ts\n");
        let segment = &manifest.segments[0];

        assert_eq!(manifest.origin_manifest_segment_cnt, 1);
        assert_eq!(segment.duration_ms, 4_567);
        assert_eq!(segment.resolved_origin_url, "http://origin.example.com/live/final/media/seg001.ts");
    }

    #[test]
    fn aes_128_identity_key_and_method_none_are_segment_local_normal_state() {
        let manifest = normal_manifest(
            "#EXTM3U\n#EXT-X-KEY:METHOD=AES-128,URI=\"key.bin\",IV=0x00000000000000000000000000000001,KEYFORMAT=\"identity\",KEYFORMATVERSIONS=\"1\"\n#EXTINF:4,\n1.ts\n#EXT-X-KEY:METHOD=NONE\n#EXTINF:4,\n2.ts\n",
        );

        let encryption = manifest.segments[0].encryption.as_ref().expect("first segment encrypted");
        assert_eq!(encryption.resolved_origin_uri, "http://origin.example.com/live/final/key.bin");
        assert_eq!(encryption.iv.as_deref(), Some("0x00000000000000000000000000000001"));
        assert_eq!(encryption.key_format.as_deref(), Some("identity"));
        assert_eq!(encryption.key_format_versions.as_deref(), Some("1"));
        assert!(manifest.segments[1].encryption.is_none());
    }

    #[test]
    fn aes_128_iv_accepts_uppercase_hex_prefix() {
        let manifest = normal_manifest(
            "#EXTM3U\n#EXT-X-KEY:METHOD=AES-128,URI=\"key.bin\",IV=0X0000000000000000000000000000000A\n#EXTINF:4,\n1.ts\n",
        );

        assert_eq!(
            manifest.segments[0].encryption.as_ref().and_then(|encryption| encryption.iv.as_deref()),
            Some("0X0000000000000000000000000000000A")
        );
    }

    #[test]
    fn unsupported_or_unsafe_key_attributes_trigger_typed_transient_passthrough() {
        for key in [
            "METHOD=SAMPLE-AES,URI=\"key.bin\"",
            "METHOD=AES-128,URI=\"key.bin\",KEYFORMAT=\"com.example\"",
            "METHOD=AES-128,URI=\"key.bin\",IV=0x1",
            "METHOD=AES-128,URI=\"key.bin\",UNSUPPORTED=1",
            "METHOD=NONE,URI=\"key.bin\"",
        ] {
            let outcome = parse_origin_media_manifest(&format!("#EXTM3U\n#EXT-X-KEY:{key}\n"), BASE_URL);
            assert_eq!(
                outcome,
                OriginManifestParseOutcome::TransientPassthrough { reason: OriginManifestTransientReason::ExtXKey }
            );
        }
    }

    #[test]
    fn unsupported_tag_triggers_transient_passthrough() {
        let outcome = parse_origin_media_manifest("#EXTM3U\n#EXT-X-PART:DURATION=1.0,URI=\"part.ts\"\n", BASE_URL);

        assert_eq!(
            outcome,
            OriginManifestParseOutcome::TransientPassthrough {
                reason: OriginManifestTransientReason::UnsupportedTag { tag: "#EXT-X-PART".to_string() }
            }
        );
    }

    #[test]
    fn ordinary_live_playlist_is_rolling() {
        let semantics = parse_manifest_semantics("#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXTINF:4,\nseg.ts\n");

        assert_eq!(semantics.playlist_type, None);
        assert!(!semantics.playlist_type_tag_present);
        assert!(!semantics.end_list);
        assert_eq!(semantics.lifecycle(), HlsManifestLifecycle::Rolling);
        assert_eq!(semantics.window_policy(), HlsManifestWindowPolicy::ApplyLiveWindow);
    }

    #[test]
    fn event_without_endlist_is_rolling() {
        let semantics = parse_manifest_semantics("#EXTM3U\n#EXT-X-PLAYLIST-TYPE:EVENT\n#EXTINF:4,\nseg.ts\n");

        assert_eq!(semantics.playlist_type, Some(HlsPlaylistType::Event));
        assert!(semantics.playlist_type_tag_present);
        assert!(!semantics.end_list);
        assert_eq!(semantics.lifecycle(), HlsManifestLifecycle::Rolling);
        assert_eq!(semantics.window_policy(), HlsManifestWindowPolicy::PreserveFullManifest);
    }

    #[test]
    fn event_with_endlist_is_finalized() {
        let semantics =
            parse_manifest_semantics("#EXTM3U\n#EXT-X-PLAYLIST-TYPE:EVENT\n#EXTINF:4,\nseg.ts\n#EXT-X-ENDLIST\n");

        assert_eq!(semantics.playlist_type, Some(HlsPlaylistType::Event));
        assert!(semantics.playlist_type_tag_present);
        assert!(semantics.end_list);
        assert_eq!(semantics.lifecycle(), HlsManifestLifecycle::Finalized);
        assert_eq!(semantics.window_policy(), HlsManifestWindowPolicy::PreserveFullManifest);
    }

    #[test]
    fn vod_playlist_is_finalized() {
        let semantics = parse_manifest_semantics("#EXTM3U\n#EXT-X-PLAYLIST-TYPE:VOD\n#EXTINF:4,\nseg.ts\n");

        assert_eq!(semantics.playlist_type, Some(HlsPlaylistType::Vod));
        assert_eq!(semantics.lifecycle(), HlsManifestLifecycle::Finalized);
        assert_eq!(semantics.window_policy(), HlsManifestWindowPolicy::PreserveFullManifest);
    }

    #[test]
    fn endlist_without_playlist_type_is_finalized_and_preserved() {
        let semantics = parse_manifest_semantics("#EXTM3U\n#EXTINF:4,\nseg.ts\n#EXT-X-ENDLIST\n");

        assert_eq!(semantics.playlist_type, None);
        assert!(!semantics.playlist_type_tag_present);
        assert!(semantics.end_list);
        assert_eq!(semantics.lifecycle(), HlsManifestLifecycle::Finalized);
        assert_eq!(semantics.window_policy(), HlsManifestWindowPolicy::PreserveFullManifest);
    }

    #[test]
    fn unknown_playlist_type_does_not_finalize_without_endlist() {
        let semantics = parse_manifest_semantics("#EXTM3U\n#EXT-X-PLAYLIST-TYPE:UNKNOWN\n#EXTINF:4,\nseg.ts\n");

        assert_eq!(semantics.playlist_type, None);
        assert!(semantics.playlist_type_tag_present);
        assert_eq!(semantics.lifecycle(), HlsManifestLifecycle::Rolling);
        assert_eq!(semantics.window_policy(), HlsManifestWindowPolicy::PreserveFullManifest);
    }

    #[test]
    fn finalized_tags_do_not_enter_normal_cache_timeline() {
        let body = "#EXTM3U\n#EXT-X-PLAYLIST-TYPE:EVENT\n#EXTINF:4,\nseg.ts\n#EXT-X-ENDLIST\n";

        assert_eq!(parse_manifest_semantics(body).lifecycle(), HlsManifestLifecycle::Finalized);
        assert_eq!(
            parse_origin_media_manifest(body, BASE_URL),
            OriginManifestParseOutcome::TransientPassthrough {
                reason: OriginManifestTransientReason::UnsupportedTag { tag: "#EXT-X-PLAYLIST-TYPE".to_string() }
            }
        );

        let endlist_only = "#EXTM3U\n#EXTINF:4,\nseg.ts\n#EXT-X-ENDLIST\n";
        assert_eq!(
            parse_origin_media_manifest(endlist_only, BASE_URL),
            OriginManifestParseOutcome::TransientPassthrough {
                reason: OriginManifestTransientReason::UnsupportedTag { tag: "#EXT-X-ENDLIST".to_string() }
            }
        );
    }

    #[test]
    fn ext_x_map_is_parsed_with_resolved_uri() {
        let manifest = normal_manifest("#EXTM3U\n#EXT-X-MAP:URI=\"init.mp4\"\n#EXTINF:4.0,\nseg001.m4s\n");

        assert_eq!(manifest.maps[0].resolved_origin_uri, "http://origin.example.com/live/final/init.mp4");
        assert_eq!(manifest.segments[0].map_ref, Some(0));
    }

    #[test]
    fn ext_x_map_relative_uri_is_resolved_against_final_manifest_url_after_redirect() {
        let final_manifest_url = "https://cdn.example.net/live/redirected/playlist.m3u8";
        let outcome = parse_origin_media_manifest(
            "#EXTM3U\n#EXT-X-MAP:URI=\"init.mp4\"\n#EXTINF:4.0,\nseg001.m4s\n",
            final_manifest_url,
        );
        let OriginManifestParseOutcome::Normal(manifest) = outcome else {
            panic!("manifest should parse as normal timeline");
        };

        assert_eq!(manifest.maps[0].resolved_origin_uri, "https://cdn.example.net/live/redirected/init.mp4");
        assert_eq!(manifest.segments[0].resolved_origin_url, "https://cdn.example.net/live/redirected/seg001.m4s");
    }

    #[test]
    fn byterange_with_explicit_offset_is_parsed() {
        let manifest = normal_manifest("#EXTM3U\n#EXT-X-BYTERANGE:500@1000\n#EXTINF:4.0,\nbig.m4s\n");

        assert_eq!(manifest.segments[0].origin_byte_range, Some(ParsedByteRange { length: 500, offset: 1_000 }));
    }

    #[test]
    fn byterange_without_offset_uses_previous_offset_for_same_uri() {
        let manifest = normal_manifest(
            "#EXTM3U\n#EXT-X-BYTERANGE:500@1000\n#EXTINF:4.0,\nbig.m4s\n#EXT-X-BYTERANGE:250\n#EXTINF:4.0,\nbig.m4s\n",
        );

        assert_eq!(manifest.segments[1].origin_byte_range, Some(ParsedByteRange { length: 250, offset: 1_500 }));
    }

    #[test]
    fn byterange_without_previous_offset_fails_controlled() {
        let outcome = parse_origin_media_manifest("#EXTM3U\n#EXT-X-BYTERANGE:250\n#EXTINF:4.0,\nbig.m4s\n", BASE_URL);

        assert_eq!(
            outcome,
            OriginManifestParseOutcome::TransientPassthrough {
                reason: OriginManifestTransientReason::ParserUnsupportedFeature {
                    feature: "byterange_without_resolvable_offset".to_string()
                }
            }
        );
    }

    #[test]
    fn byterange_offset_overflow_triggers_parser_unsupported_feature() {
        let body = "#EXTM3U\n#EXT-X-BYTERANGE:2@18446744073709551614\n#EXTINF:4.0,\nbig.m4s\n";
        let outcome = parse_origin_media_manifest(body, BASE_URL);

        assert_eq!(
            outcome,
            OriginManifestParseOutcome::TransientPassthrough {
                reason: OriginManifestTransientReason::ParserUnsupportedFeature {
                    feature: "byterange_offset_overflow".to_string()
                }
            }
        );
    }

    #[test]
    fn discontinuity_and_discontinuity_sequence_are_parsed() {
        let manifest = normal_manifest(
            "#EXTM3U\n#EXT-X-DISCONTINUITY-SEQUENCE:7\n#EXT-X-DISCONTINUITY\n#EXTINF:4.0,\nseg001.ts\n",
        );

        assert_eq!(manifest.discontinuity_sequence, Some(7));
        assert!(manifest.segments[0].discontinuity_before);
    }

    #[test]
    fn program_date_time_and_daterange_attach_to_next_segment() {
        let manifest = normal_manifest(
            "#EXTM3U\n#EXT-X-PROGRAM-DATE-TIME:2026-05-27T10:11:12Z\n#EXT-X-DATERANGE:ID=\"ad-1\",START-DATE=\"2026-05-27T10:11:12Z\"\n#EXTINF:4.0,\nseg001.ts\n",
        );
        let segment = &manifest.segments[0];

        assert_eq!(segment.program_date_time.as_deref(), Some("2026-05-27T10:11:12Z"));
        assert_eq!(
            segment.daterange_tags_before,
            vec!["#EXT-X-DATERANGE:ID=\"ad-1\",START-DATE=\"2026-05-27T10:11:12Z\"".to_string()]
        );
    }

    #[test]
    fn version_and_target_duration_are_parsed() {
        let manifest =
            normal_manifest("#EXTM3U\n#EXT-X-VERSION:6\n#EXT-X-TARGETDURATION:10\n#EXTINF:4.0,\nseg001.ts\n");

        assert_eq!(manifest.version, Some(6));
        assert_eq!(manifest.target_duration, Some(10));
    }

    #[test]
    fn manifest_timing_parses_target_duration_and_last_extinf() {
        let timing = parse_manifest_timing(
            "#EXTM3U\n#EXT-X-TARGETDURATION:10\n#EXTINF:4.000,\na.ts\n#EXT-X-KEY:METHOD=AES-128,URI=\"k\"\n#EXTINF:6.250,\nb.ts\n",
        );

        assert_eq!(timing.target_duration_ms, Some(10_000));
        assert_eq!(timing.last_segment_duration_ms, Some(6_250));
    }

    #[test]
    fn manifest_timing_normalizes_extinf_fraction_to_milliseconds() {
        assert_eq!(
            parse_manifest_timing("#EXTM3U\n#EXTINF:9.23,title\nseg.ts\n").last_segment_duration_ms,
            Some(9_230)
        );
        assert_eq!(parse_manifest_timing("#EXTM3U\n#EXTINF:7,\nseg.ts\n").last_segment_duration_ms, Some(7_000));
    }

    #[test]
    fn manifest_validity_prefers_extinf_sum() {
        let validity =
            parse_manifest_validity("#EXTM3U\n#EXT-X-TARGETDURATION:10\n#EXTINF:4.000,\na.ts\n#EXTINF:6.250,\nb.ts\n")
                .expect("validity");

        assert_eq!(validity.playlist_duration_ms, 10_250);
        assert_eq!(validity.segment_count, 2);
        assert_eq!(validity.source, ParsedManifestValiditySource::ExtInfSum);
    }

    #[test]
    fn manifest_validity_falls_back_to_target_duration() {
        let validity =
            parse_manifest_validity("#EXTM3U\n#EXT-X-TARGETDURATION:12\n#EXTINF:x,\na.ts\n#EXTINF:y,\nb.ts\n")
                .expect("validity");

        assert_eq!(validity.playlist_duration_ms, 24_000);
        assert_eq!(validity.segment_count, 2);
        assert_eq!(validity.source, ParsedManifestValiditySource::TargetDuration);
    }

    #[test]
    fn manifest_validity_falls_back_to_segment_count_times_15_seconds() {
        let validity = parse_manifest_validity("#EXTM3U\n#EXTINF:x,\na.ts\n#EXTINF:y,\nb.ts\n").expect("validity");

        assert_eq!(validity.playlist_duration_ms, 30_000);
        assert_eq!(validity.segment_count, 2);
        assert_eq!(validity.source, ParsedManifestValiditySource::Fallback);
    }
}
