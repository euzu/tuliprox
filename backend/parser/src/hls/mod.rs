use shared::{
    concat_string,
    defaults::{HLS_EXT, HLS_PREFIX},
    utils::{extract_extension_from_url, is_hls_url, open_hls_resource_url, seal_hls_resource_url, CONSTANTS},
};
use std::{borrow::Cow, str};
use tuliprox_core::model::ProxyUserCredentials;
use url::Url;

pub mod origin_manifest;

const TOKEN_SEPARATOR: char = '\x1F';
const TOKEN_SEPARATOR_STR: &str = "\x1F";

/// Explicit resource kind sealed into an HLS token, so the token route does not have to guess
/// manifest vs. media from the URL extension.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HlsResourceKind {
    Manifest(HlsManifestSource),
    Media,
}

/// Where a sealed manifest URL comes from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HlsManifestSource {
    /// Provider entry URL; the alias rewrite can move it to another provider account.
    Entry,
    /// Child URL resolved from an upstream master, possibly on a CDN host.
    Child,
}

impl HlsResourceKind {
    const fn token_field(self) -> &'static str {
        match self {
            Self::Manifest(HlsManifestSource::Entry) => "me",
            Self::Manifest(HlsManifestSource::Child) => "mc",
            Self::Media => "m",
        }
    }

    fn from_token_field(value: &str) -> Option<Self> {
        match value {
            "me" => Some(Self::Manifest(HlsManifestSource::Entry)),
            "mc" => Some(Self::Manifest(HlsManifestSource::Child)),
            "m" => Some(Self::Media),
            _ => None,
        }
    }

    pub const fn is_manifest(self) -> bool { matches!(self, Self::Manifest(_)) }
}

/// Decoded content of a sealed HLS resource token.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HlsResourceToken {
    pub session_token: Option<String>,
    pub url: String,
    /// `None` for legacy tokens and for references from unknown tags.
    pub kind: Option<HlsResourceKind>,
    /// Provider (account) whose credentials or resolution produced `url`.
    pub origin_provider: Option<String>,
    /// Failover-group member that produced `url`; `None` for legacy tokens and non-group sessions.
    pub origin_member_vid: Option<u32>,
}

impl HlsResourceToken {
    /// Manifest vs. media decision for the token route; falls back to the URL heuristic.
    pub fn is_manifest(&self) -> bool { self.kind.map_or_else(|| is_hls_url(&self.url), HlsResourceKind::is_manifest) }
}

/// Seals an HLS resource token and appends the path extension for the emitted URI.
/// Manifest tokens always end in `.m3u8`, so strict players treat them as playlists.
pub fn create_hls_resource_token(
    secret: &[u8; 16],
    session_token: Option<&str>,
    stream_url: &str,
    kind: Option<HlsResourceKind>,
    origin_provider: Option<&str>,
    origin_member_vid: Option<u32>,
) -> String {
    let member = origin_member_vid.map(|vid| vid.to_string()).unwrap_or_default();
    let payload = concat_string!(
        session_token.unwrap_or_default(),
        TOKEN_SEPARATOR_STR,
        stream_url,
        TOKEN_SEPARATOR_STR,
        kind.map_or("", HlsResourceKind::token_field),
        TOKEN_SEPARATOR_STR,
        origin_provider.unwrap_or_default(),
        TOKEN_SEPARATOR_STR,
        &member
    );
    let token = seal_hls_resource_url(secret, &payload);
    let ext = if kind.is_some_and(HlsResourceKind::is_manifest) {
        Some(HLS_EXT)
    } else {
        extract_extension_from_url(stream_url)
    };
    match ext {
        Some(ext) => concat_string!(&token, ext),
        None => token,
    }
}

fn remove_any_ext(s: &str) -> &str {
    match s.rsplit_once('.') {
        Some((base, _)) => base,
        None => s,
    }
}

pub fn get_hls_session_token_and_url_from_token(secret: &[u8; 16], token: &str) -> Option<HlsResourceToken> {
    let decrypted = open_hls_resource_url(secret, remove_any_ext(token)).ok()?;
    let parts: Vec<&str> = decrypted.split(TOKEN_SEPARATOR).collect();
    match parts.as_slice() {
        [session, url, kind, origin, member] => Some(HlsResourceToken {
            session_token: (!session.is_empty()).then(|| (*session).to_string()),
            url: (*url).to_string(),
            kind: HlsResourceKind::from_token_field(kind),
            origin_provider: (!origin.is_empty()).then(|| (*origin).to_string()),
            origin_member_vid: member.parse().ok(),
        }),
        [session, url, kind, origin] => Some(HlsResourceToken {
            session_token: (!session.is_empty()).then(|| (*session).to_string()),
            url: (*url).to_string(),
            kind: HlsResourceKind::from_token_field(kind),
            origin_provider: (!origin.is_empty()).then(|| (*origin).to_string()),
            origin_member_vid: None,
        }),
        [session, url] => Some(HlsResourceToken {
            session_token: Some((*session).to_string()),
            url: (*url).to_string(),
            kind: None,
            origin_provider: None,
            origin_member_vid: None,
        }),
        [url] => Some(HlsResourceToken {
            session_token: None,
            url: (*url).to_string(),
            kind: None,
            origin_provider: None,
            origin_member_vid: None,
        }),
        _ => None,
    }
}

/// Builds the proxied `/hls/...` URI for a sealed resource token.
pub fn build_hls_resource_uri(
    base_url: &str,
    user: &ProxyUserCredentials,
    target_id: u16,
    input_id: u16,
    virtual_id: u32,
    token: &str,
) -> String {
    format!("{base_url}/{HLS_PREFIX}/{}/{}/{target_id}/{input_id}/{virtual_id}/{token}", user.username, user.password)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HlsPlaylistKind {
    Master,
    Media,
    Invalid,
}

/// Strips a leading UTF-8 BOM; classification and rewriting must see the same input.
pub fn normalize_hls_playlist(content: &str) -> &str { content.strip_prefix('\u{FEFF}').unwrap_or(content) }

/// Classifies playlist content line by line. Tags are matched with `starts_with` on trimmed
/// lines only, so tag names inside titles never change the kind.
pub fn classify_hls_playlist(content: &str) -> HlsPlaylistKind {
    let mut lines = normalize_hls_playlist(content).lines().map(str::trim).filter(|line| !line.is_empty());
    if !lines.next().is_some_and(|line| line.starts_with("#EXTM3U")) {
        return HlsPlaylistKind::Invalid;
    }
    let mut is_media = false;
    for line in lines {
        // A URI line that references another playlist makes this a master, even without
        // `#EXT-X-STREAM-INF` (some providers list chunklists under `#EXTINF`).
        if line.starts_with("#EXT-X-STREAM-INF")
            || line.starts_with("#EXT-X-I-FRAME-STREAM-INF")
            || (!line.starts_with('#') && is_hls_url(line))
        {
            return HlsPlaylistKind::Master;
        }
        is_media |= line.starts_with("#EXT-X-TARGETDURATION") || line.starts_with("#EXTINF");
    }
    if is_media {
        HlsPlaylistKind::Media
    } else {
        HlsPlaylistKind::Invalid
    }
}

fn tag_uri_resource_kind(playlist_kind: HlsPlaylistKind, line: &str) -> Option<HlsResourceKind> {
    let tag = line.split_once(':').map_or(line, |(tag, _)| tag);
    match (playlist_kind, tag) {
        (HlsPlaylistKind::Master, "#EXT-X-MEDIA" | "#EXT-X-I-FRAME-STREAM-INF") => {
            Some(HlsResourceKind::Manifest(HlsManifestSource::Child))
        }
        (HlsPlaylistKind::Master, "#EXT-X-SESSION-KEY")
        | (HlsPlaylistKind::Media, "#EXT-X-MAP" | "#EXT-X-KEY" | "#EXT-X-PART" | "#EXT-X-PRELOAD-HINT") => {
            Some(HlsResourceKind::Media)
        }
        _ => None,
    }
}

const fn uri_line_resource_kind(playlist_kind: HlsPlaylistKind) -> Option<HlsResourceKind> {
    match playlist_kind {
        HlsPlaylistKind::Master => Some(HlsResourceKind::Manifest(HlsManifestSource::Child)),
        HlsPlaylistKind::Media => Some(HlsResourceKind::Media),
        HlsPlaylistKind::Invalid => None,
    }
}

pub struct RewriteHlsProps<'a> {
    pub secret: &'a [u8; 16],
    pub base_url: &'a str,
    pub content: &'a str,
    pub hls_url: String,
    pub target_id: u16,
    pub virtual_id: u32,
    pub input_id: u16,
    pub user_token: Option<&'a str>,
    /// Provider (account) that served the playlist being rewritten.
    pub origin_provider: Option<&'a str>,
    /// Failover-group member that produced the child URLs; `None` outside group sessions.
    pub origin_member_vid: Option<u32>,
    /// Kind of `content` when the caller has classified it already; classified here otherwise.
    pub playlist_kind: Option<HlsPlaylistKind>,
    /// Opt-in timeline rebase for a switched failover-group member's media playlist. `None` keeps
    /// the rewrite byte-identical for everyone else (archive, single-item and first serves).
    pub rebase: Option<HlsMediaSequenceRebase>,
}

/// Timeline rebase of a media playlist after a failover-group member switch: the client media
/// sequence continues monotonically, a discontinuity marks the switch point and the
/// discontinuity sequence is advanced once the boundary leaves the playlist window.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HlsMediaSequenceRebase {
    /// Value written into `EXT-X-MEDIA-SEQUENCE` of the media playlist.
    pub media_sequence: u64,
    /// Insert a bare `EXT-X-DISCONTINUITY` before the first media segment.
    pub insert_discontinuity: bool,
    /// Value written into `EXT-X-DISCONTINUITY-SEQUENCE` (inserted when absent and a discontinuity
    /// is added).
    pub discontinuity_sequence: u64,
}

/// `EXT-X-MEDIA-SEQUENCE` value of a media playlist; `None` when the tag is absent.
pub fn media_playlist_media_sequence(content: &str) -> Option<u64> {
    normalize_hls_playlist(content)
        .lines()
        .map(str::trim)
        .find_map(|line| line.strip_prefix("#EXT-X-MEDIA-SEQUENCE:").and_then(|value| value.trim().parse().ok()))
}

/// `SKIPPED-SEGMENTS` of the `EXT-X-SKIP` tag of a delta playlist; 0 for a full playlist.
/// Commas inside quoted values (`RECENTLY-REMOVED-DATERANGES`) do not separate attributes. The list
/// is split here instead of with `origin_manifest::parse_attribute_list`, which rejects the tab that
/// separates the IDs in `RECENTLY-REMOVED-DATERANGES`.
fn media_playlist_skipped_segments(content: &str) -> u64 {
    let Some(attributes) =
        normalize_hls_playlist(content).lines().map(str::trim).find_map(|line| line.strip_prefix("#EXT-X-SKIP:"))
    else {
        return 0;
    };
    let mut quoted = false;
    attributes
        .split(|ch| {
            if ch == '"' {
                quoted = !quoted;
            }
            ch == ',' && !quoted
        })
        .find_map(|attribute| {
            let (name, value) = attribute.split_once('=')?;
            (name.trim() == "SKIPPED-SEGMENTS").then(|| value.trim().parse().ok()).flatten()
        })
        .unwrap_or(0)
}

/// `EXT-X-DISCONTINUITY-SEQUENCE` value of a media playlist; `None` when the tag is absent (RFC 8216
/// section 4.3.3.3 then defines it as 0). It counts the upstream discontinuities that already left
/// the window, so a rebase caller adds its advance to the upstream value instead of replacing it.
pub fn media_playlist_discontinuity_sequence(content: &str) -> Option<u64> {
    normalize_hls_playlist(content).lines().map(str::trim).find_map(|line| {
        line.strip_prefix("#EXT-X-DISCONTINUITY-SEQUENCE:").and_then(|value| value.trim().parse().ok())
    })
}

/// Number of media segment URI lines (non-empty lines that do not start with `#`).
pub fn media_playlist_segment_count(content: &str) -> u64 {
    normalize_hls_playlist(content)
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty() && !line.starts_with('#'))
        .count() as u64
}

fn is_direct_archive_start_query_key(key: &str) -> bool {
    key.eq_ignore_ascii_case("utc") || key.eq_ignore_ascii_case("utcstart")
}

fn is_contextual_archive_start_query_key(key: &str) -> bool {
    key.eq_ignore_ascii_case("start") || key.eq_ignore_ascii_case("timestamp")
}

fn is_archive_start_context_query_key(key: &str) -> bool {
    key.eq_ignore_ascii_case("end")
        || key.eq_ignore_ascii_case("duration")
        || key.eq_ignore_ascii_case("lutc")
        || key.eq_ignore_ascii_case("offset")
}

fn has_archive_start_query(url: &Url) -> bool {
    let has_context = url.query_pairs().any(|(key, _)| is_archive_start_context_query_key(&key));
    url.query_pairs().any(|(key, _)| {
        is_direct_archive_start_query_key(&key) || (has_context && is_contextual_archive_start_query_key(&key))
    })
}

fn preserve_archive_start_query(base: &Url, mut target: Url) -> Url {
    let has_context = base.query_pairs().any(|(key, _)| is_archive_start_context_query_key(&key));
    if !has_archive_start_query(base) {
        return target;
    }

    for (key, value) in base.query_pairs() {
        let is_start =
            is_direct_archive_start_query_key(&key) || (has_context && is_contextual_archive_start_query_key(&key));
        let already_present = if is_start {
            has_archive_start_query(&target)
        } else {
            target.query_pairs().any(|(target_key, _)| target_key.eq_ignore_ascii_case(&key))
        };
        if (is_start || is_archive_start_context_query_key(&key)) && !already_present {
            target.query_pairs_mut().append_pair(&key, &value);
        }
    }
    target
}

fn is_bounded_flussonic_hls_url(url: &Url) -> bool {
    url.path_segments().and_then(Iterator::last).is_some_and(|file| {
        matches!(crate::m3u_format::parse_flussonic_archive_file(file),
            Some(crate::m3u_format::FlussonicArchiveKind::Archive { duration, extension: ".m3u8", .. })
                if duration.parse::<u64>().is_ok_and(|duration| duration > 0))
    })
}

fn preserve_bounded_archive_query(base: &Url, mut target: Url) -> Url {
    // Child URIs can supply their own credentials; inherit only missing query keys.
    for (key, value) in base.query_pairs() {
        if !target.query_pairs().any(|(target_key, _)| target_key.eq_ignore_ascii_case(&key)) {
            target.query_pairs_mut().append_pair(&key, &value);
        }
    }
    target
}

fn preserve_token_query(base: &Url, mut target: Url) -> Url {
    let target_has_token = target.query_pairs().any(|(key, _)| key.eq_ignore_ascii_case("token"));
    if target_has_token {
        return target;
    }

    if let Some((key, value)) = base.query_pairs().find(|(key, _)| key.eq_ignore_ascii_case("token")) {
        target.query_pairs_mut().append_pair(&key, &value);
    }
    target
}

fn has_same_origin(left: &Url, right: &Url) -> bool {
    matches!(left.scheme(), "ftp" | "http" | "https" | "ws" | "wss")
        && left.scheme() == right.scheme()
        && left.host() == right.host()
        && left.port_or_known_default() == right.port_or_known_default()
}

/// Rewrites an HLS URI relative to a base playlist URL.
/// Bounded Flussonic archives inherit source queries for resources on the same origin.
/// Other absolute URIs are returned unchanged.
/// `None` for a URI the proxy must not use: only a local playlist may name files or other schemes.
pub fn rewrite_hls_url<'a>(base: &'a str, reference: &'a str) -> Option<Cow<'a, str>> {
    rewrite_hls_url_with_archive_context(base, reference, false)
}

/// `data:` and `skd:` URIs in tag attributes are resolved by the player, never by the proxy.
pub fn is_player_resolved_hls_uri(uri: &str) -> bool {
    Url::parse(uri).is_ok_and(|url| matches!(url.scheme(), "data" | "skd"))
}

fn rewrite_hls_url_with_archive_context<'a>(
    base: &'a str,
    reference: &'a str,
    bounded_archive: bool,
) -> Option<Cow<'a, str>> {
    if let Ok(target) = Url::parse(reference) {
        let base_url = Url::parse(base).ok();
        let is_local_playlist = base_url.as_ref().is_some_and(|base_url| base_url.scheme() == "file");
        if !is_local_playlist && !matches!(target.scheme(), "http" | "https" | "provider") {
            return None;
        }
        if let Some(base_url) = base_url {
            if (bounded_archive || is_bounded_flussonic_hls_url(&base_url)) && has_same_origin(&base_url, &target) {
                return Some(Cow::Owned(preserve_bounded_archive_query(&base_url, target).into()));
            }
        }
        return Some(Cow::Borrowed(reference));
    }

    let Ok(base_url) = Url::parse(base) else {
        return Some(Cow::Borrowed(reference));
    };

    let rewritten = base_url.join(reference).map_or(Cow::Borrowed(reference), |mut target| {
        let is_same_origin = has_same_origin(&target, &base_url);
        if is_same_origin {
            target = if bounded_archive || is_bounded_flussonic_hls_url(&base_url) {
                preserve_bounded_archive_query(&base_url, target)
            } else {
                preserve_token_query(&base_url, target)
            };
        }
        let is_same_origin_child_playlist = is_same_origin
            && extract_extension_from_url(target.as_str())
                .is_some_and(|extension| extension.eq_ignore_ascii_case(HLS_EXT));
        Cow::Owned(if is_same_origin_child_playlist {
            preserve_archive_start_query(&base_url, target).into()
        } else {
            target.into()
        })
    });
    Some(rewritten)
}

fn bounded_archive_session_virtual_id(token: &str, username: &str) -> Option<u32> {
    let payload = token.strip_prefix("m3u-catchup|").or_else(|| token.strip_prefix("catchup|"))?;
    let (fingerprint, subject) = payload.split_once('|')?;
    // Match the authenticated username before parsing fields; usernames may contain separators.
    let archive = subject.strip_prefix(username)?.strip_prefix('|')?;
    let mut fields = archive.split('|');
    let virtual_id = fields.next()?.parse::<u32>().ok()?;
    if fingerprint.is_empty() || username.is_empty() || fields.next()? != "archive" {
        return None;
    }
    fields.next()?.parse::<u64>().ok()?;
    if fields.next()?.parse::<u64>().ok()? == 0 {
        return None;
    }
    match (fields.next(), fields.next()) {
        (None | Some(".m3u8" | ".ts"), None) => Some(virtual_id),
        _ => None,
    }
}

fn rewrite_hls_resource_url<'a>(
    props: &'a RewriteHlsProps,
    reference: &'a str,
    username: &str,
) -> Option<Cow<'a, str>> {
    // The range identity survives child playlists whose filenames no longer identify the archive.
    let bounded_archive = props.user_token.and_then(|token| bounded_archive_session_virtual_id(token, username))
        == Some(props.virtual_id);
    rewrite_hls_url_with_archive_context(&props.hls_url, reference, bounded_archive)
}

fn rewrite_uri_attrib<'a>(
    line: &'a str,
    props: &RewriteHlsProps,
    user: &ProxyUserCredentials,
    playlist_kind: HlsPlaylistKind,
) -> Option<Cow<'a, str>> {
    let Some(caps) = CONSTANTS.re_hls_uri.captures(line) else {
        return Some(Cow::Borrowed(line));
    };

    let uri = &caps[1];
    if is_player_resolved_hls_uri(uri) {
        return Some(Cow::Borrowed(line));
    }
    let rewritten = rewrite_hls_resource_url(props, uri, &user.username)?;
    let final_uri = rewrite_resource_uri(props, user, &rewritten, tag_uri_resource_kind(playlist_kind, line));

    Some(Cow::Owned(CONSTANTS.re_hls_uri.replace(line, format!(r#"URI="{final_uri}""#)).to_string()))
}

fn rewrite_resource_uri(
    props: &RewriteHlsProps,
    user: &ProxyUserCredentials,
    resource_url: &str,
    kind: Option<HlsResourceKind>,
) -> String {
    let token = create_hls_resource_token(
        props.secret,
        props.user_token,
        resource_url,
        kind,
        props.origin_provider,
        props.origin_member_vid,
    );
    build_hls_resource_uri(props.base_url, user, props.target_id, props.input_id, props.virtual_id, &token)
}

/// Removes Low-Latency HLS signalling from a playlist tag line. The proxy does not forward
/// blocking playlist reload directives (`_HLS_msn`, `_HLS_part`, `_HLS_skip`) to the origin, and a
/// server that offers partial segments must support blocking reload, so proxied playlists are
/// served as regular HLS: part, preload-hint, rendition-report and part-inf tags are dropped and
/// `#EXT-X-SERVER-CONTROL` keeps only `HOLD-BACK`. `#EXT-X-SKIP` of a delta playlist stays: dropping
/// it would shift the sequence number of every listed segment. Returns `None` when the line is dropped.
pub fn strip_low_latency_hls_tag(line: &str) -> Option<Cow<'_, str>> {
    const DROPPED_TAGS: [&str; 4] =
        ["#EXT-X-PART:", "#EXT-X-PART-INF:", "#EXT-X-PRELOAD-HINT:", "#EXT-X-RENDITION-REPORT:"];
    const SERVER_CONTROL: &str = "#EXT-X-SERVER-CONTROL:";
    let trimmed = line.trim();
    if DROPPED_TAGS.iter().any(|tag| trimmed.starts_with(tag)) {
        return None;
    }
    let Some(attributes) = trimmed.strip_prefix(SERVER_CONTROL) else {
        return Some(Cow::Borrowed(line));
    };
    let kept = attributes
        .split(',')
        .map(str::trim)
        .filter(|attribute| attribute.split_once('=').is_some_and(|(name, _)| name.trim() == "HOLD-BACK"))
        .collect::<Vec<_>>();
    (!kept.is_empty()).then(|| Cow::Owned(concat_string!(SERVER_CONTROL, &kept.join(","))))
}

pub fn rewrite_hls(user: &ProxyUserCredentials, props: &RewriteHlsProps) -> String {
    let content = normalize_hls_playlist(props.content);
    let playlist_kind = props.playlist_kind.unwrap_or_else(|| classify_hls_playlist(content));
    let rebase = (playlist_kind == HlsPlaylistKind::Media).then_some(props.rebase).flatten();
    let has_media_sequence = rebase.is_some() && content.lines().any(|line| line.starts_with("#EXT-X-MEDIA-SEQUENCE:"));
    let has_discontinuity_sequence =
        rebase.is_some() && content.lines().any(|line| line.starts_with("#EXT-X-DISCONTINUITY-SEQUENCE:"));
    // Without an explicit IV, the client derives the AES IV from the media sequence number. A rebased
    // sequence would change it, so the upstream sequence is pinned as an explicit IV per segment. In a
    // delta playlist the first listed segment follows the skipped ones.
    let pinned_iv_base = rebase
        .map(|rebase| (rebase, media_playlist_media_sequence(content).unwrap_or(0)))
        .filter(|(rebase, upstream_sequence)| rebase.media_sequence != *upstream_sequence)
        .map(|(_, upstream_sequence)| upstream_sequence.saturating_add(media_playlist_skipped_segments(content)));
    let mut implicit_iv_key: Option<String> = None;
    let mut segment_index = 0_u64;
    let mut keyed_segment_index: Option<u64> = None;
    let mut result = Vec::new();
    let mut inserted_rebase_header = false;
    for line in content.lines() {
        if line.trim().is_empty() {
            continue;
        }

        // skip comments
        if line.starts_with('#') {
            let Some(line) = strip_low_latency_hls_tag(line) else {
                continue;
            };
            let line = line.as_ref();
            if let Some(rebase) = rebase {
                if line.starts_with("#EXT-X-MEDIA-SEQUENCE:") {
                    result.push(format!("#EXT-X-MEDIA-SEQUENCE:{}", rebase.media_sequence));
                    continue;
                }
                if line.starts_with("#EXT-X-DISCONTINUITY-SEQUENCE:") {
                    result.push(format!("#EXT-X-DISCONTINUITY-SEQUENCE:{}", rebase.discontinuity_sequence));
                    continue;
                }
                // A switch marks the first segment with a discontinuity; the rebased sequence and
                // discontinuity tags are emitted before the segment's own tags (`#EXTINF`) and before
                // any upstream `#EXT-X-DISCONTINUITY`, which must follow the discontinuity sequence.
                if !inserted_rebase_header && (line.starts_with("#EXTINF") || line.starts_with("#EXT-X-DISCONTINUITY"))
                {
                    push_rebase_header(&mut result, rebase, has_media_sequence, has_discontinuity_sequence);
                    inserted_rebase_header = true;
                }
            }
            let Some(rewritten) = rewrite_uri_attrib(line, props, user, playlist_kind) else {
                continue;
            };
            if pinned_iv_base.is_some() && line.starts_with("#EXT-X-KEY:") {
                match identity_key_iv(line) {
                    IdentityKeyIv::Implicit => {
                        implicit_iv_key = Some(rewritten.into_owned());
                        continue;
                    }
                    IdentityKeyIv::Explicit => implicit_iv_key = None,
                    IdentityKeyIv::Other => {}
                }
            }
            if line.starts_with("#EXTINF") {
                if let Some(base) = pinned_iv_base {
                    if let Some(key) = &implicit_iv_key {
                        result.push(format!("{key},IV=0x{:032X}", u128::from(base) + u128::from(segment_index)));
                        keyed_segment_index = Some(segment_index);
                    }
                }
            }
            result.push(rewritten.to_string());
            continue;
        }

        // target url
        if let Some(rebase) = rebase {
            if !inserted_rebase_header {
                push_rebase_header(&mut result, rebase, has_media_sequence, has_discontinuity_sequence);
                inserted_rebase_header = true;
            }
        }
        if let Some(base) = pinned_iv_base {
            if keyed_segment_index != Some(segment_index) {
                if let Some(key) = &implicit_iv_key {
                    result.push(format!("{key},IV=0x{:032X}", u128::from(base) + u128::from(segment_index)));
                }
            }
            segment_index = segment_index.saturating_add(1);
        }
        let Some(target_url) = rewrite_hls_resource_url(props, line, &user.username) else {
            continue;
        };
        result.push(rewrite_resource_uri(props, user, &target_url, uri_line_resource_kind(playlist_kind)));
    }
    result.push("\r\n".to_string());
    result.join("\r\n")
}

/// How an `EXT-X-KEY` tag of the `identity` key format derives its IV (RFC 8216 section 5.2).
enum IdentityKeyIv {
    /// `AES-128` or `SAMPLE-AES` without `IV`: the media sequence number is the IV.
    Implicit,
    /// An explicit IV or `METHOD=NONE`: the key does not depend on the media sequence number.
    Explicit,
    /// Another key format, or an attribute list that does not parse: left untouched.
    Other,
}

fn identity_key_iv(line: &str) -> IdentityKeyIv {
    let Some(attributes) = line.strip_prefix("#EXT-X-KEY:").and_then(origin_manifest::parse_attribute_list) else {
        return IdentityKeyIv::Other;
    };
    if attributes.get("KEYFORMAT").is_some_and(|format| !format.eq_ignore_ascii_case("identity")) {
        return IdentityKeyIv::Other;
    }
    match attributes.get("METHOD").map(String::as_str) {
        Some("AES-128" | "SAMPLE-AES") if !attributes.contains_key("IV") => IdentityKeyIv::Implicit,
        Some("AES-128" | "SAMPLE-AES" | "NONE") => IdentityKeyIv::Explicit,
        _ => IdentityKeyIv::Other,
    }
}

/// Emits the rebased sequence/discontinuity tags that the upstream playlist omits, before the
/// first media segment: the continuing `EXT-X-MEDIA-SEQUENCE`, the `EXT-X-DISCONTINUITY-SEQUENCE`
/// (kept monotonic across a switch) and, at a switch, the `EXT-X-DISCONTINUITY` boundary.
fn push_rebase_header(
    result: &mut Vec<String>,
    rebase: HlsMediaSequenceRebase,
    has_media_sequence: bool,
    has_discontinuity_sequence: bool,
) {
    if !has_media_sequence {
        result.push(format!("#EXT-X-MEDIA-SEQUENCE:{}", rebase.media_sequence));
    }
    if !has_discontinuity_sequence {
        result.push(format!("#EXT-X-DISCONTINUITY-SEQUENCE:{}", rebase.discontinuity_sequence));
    }
    if rebase.insert_discontinuity {
        result.push("#EXT-X-DISCONTINUITY".to_string());
    }
}

#[cfg(test)]
mod test {
    use super::{
        classify_hls_playlist, create_hls_resource_token, get_hls_session_token_and_url_from_token,
        media_playlist_discontinuity_sequence, media_playlist_media_sequence, media_playlist_segment_count,
        rewrite_hls, HlsManifestSource, HlsMediaSequenceRebase, HlsPlaylistKind, HlsResourceKind, HlsResourceToken,
        RewriteHlsProps, TOKEN_SEPARATOR_STR,
    };
    use rand::Rng;
    use shared::{
        defaults::HLS_PREFIX,
        utils::{seal_hls_resource_url, u32_to_base64},
    };
    use tuliprox_core::model::ProxyUserCredentials;

    fn rewrite_hls_url<'a>(base: &'a str, reference: &'a str) -> std::borrow::Cow<'a, str> {
        super::rewrite_hls_url(base, reference).expect("usable reference")
    }

    fn rewrite_hls_resource_url<'a>(
        props: &'a RewriteHlsProps,
        reference: &'a str,
        username: &str,
    ) -> std::borrow::Cow<'a, str> {
        super::rewrite_hls_resource_url(props, reference, username).expect("usable reference")
    }

    #[test]
    fn test_token_size() {
        for _i in 0..10_000 {
            let session_token = rand::rng().next_u32();
            assert_eq!(u32_to_base64(session_token).len(), 6);
        }
    }

    #[test]
    fn media_playlist_drops_references_with_local_or_unknown_schemes() {
        let secret = [7; 16];
        let content = concat!(
            "#EXTM3U\n",
            "#EXT-X-SESSION-KEY:METHOD=SAMPLE-AES,URI=\"skd://drm.example.com\"\n",
            "#EXT-X-KEY:METHOD=AES-128,URI=\"file:///etc/passwd\"\n",
            "#EXTINF:4,\nfile:///etc/passwd\n",
            "#EXTINF:4,\n FILE:/etc/passwd\n",
            "#EXTINF:4,\ndata:text/plain,x\n",
            "#EXTINF:4,\nseg.ts\n",
            "#EXTINF:4,\nprovider://cdn/seg.ts\n",
            "#EXTINF:4,\nhttps://cdn.example/seg.ts\n",
        );
        let rewritten = rewrite_hls(
            &ProxyUserCredentials::default(),
            &RewriteHlsProps {
                secret: &secret,
                base_url: "http://proxy",
                content,
                hls_url: "http://origin.example.com/live/media.m3u8".to_string(),
                target_id: 1,
                virtual_id: 42,
                input_id: 1,
                user_token: None,
                origin_provider: None,
                origin_member_vid: None,
                playlist_kind: None,
                rebase: None,
            },
        );

        let sealed_urls: Vec<String> = rewritten
            .lines()
            .filter_map(|line| line.rsplit_once('/'))
            .filter_map(|(_, token)| get_hls_session_token_and_url_from_token(&secret, token.trim_end_matches('"')))
            .map(|token| token.url)
            .collect();
        assert_eq!(
            sealed_urls,
            ["http://origin.example.com/live/seg.ts", "provider://cdn/seg.ts", "https://cdn.example/seg.ts"]
        );
        assert!(!rewritten.contains("#EXT-X-KEY"));
        assert!(rewritten.contains("\r\n#EXT-X-SESSION-KEY:METHOD=SAMPLE-AES,URI=\"skd://drm.example.com\"\r\n"));
    }

    #[test]
    fn rewrite_http_relative_segments() {
        let cases = [
            ("http://example.com/hls/playlist.m3u8", "seg001.ts", "http://example.com/hls/seg001.ts"),
            ("http://example.com/hls/playlist.m3u8", "/media/seg001.ts", "http://example.com/media/seg001.ts"),
            ("http://example.com/hls/level1/playlist.m3u8", "../seg001.ts", "http://example.com/hls/seg001.ts"),
        ];
        for (base, uri, expected) in cases {
            assert_eq!(rewrite_hls_url(base, uri), expected);
        }
    }

    #[test]
    fn rewrite_relative_hls_resources_inherit_token() {
        let base = "https://cdn.example/hls/channel/timeshift_abs-1785136500.m3u8?token=secret";

        for (reference, expected) in [
            (
                "tracks-v1a1/timeshift_abs-1785136500.m3u8",
                "https://cdn.example/hls/channel/tracks-v1a1/timeshift_abs-1785136500.m3u8?token=secret",
            ),
            (
                "tracks-v1a1/dvr-2026/07/27/12/00/00-06000.ts",
                "https://cdn.example/hls/channel/tracks-v1a1/dvr-2026/07/27/12/00/00-06000.ts?token=secret",
            ),
            ("key.bin?version=2", "https://cdn.example/hls/channel/key.bin?version=2&token=secret"),
            ("init.mp4", "https://cdn.example/hls/channel/init.mp4?token=secret"),
        ] {
            assert_eq!(rewrite_hls_url(base, reference), expected);
        }
    }

    #[test]
    fn bounded_archive_token_survives_master_variant_and_segment_rewrites() {
        let master = "https://provider.example/channel/archive-1717200000-3600.m3u8?token=a%2Fb&auth=secret";
        let variant = rewrite_hls_url(master, "tracks-v1a1/archive-1717200000-3600.m3u8");
        assert_eq!(
            variant,
            "https://provider.example/channel/tracks-v1a1/archive-1717200000-3600.m3u8?token=a%2Fb&auth=secret"
        );
        let segment = rewrite_hls_url(&variant, "dvr/segment.ts");
        assert_eq!(segment, "https://provider.example/channel/tracks-v1a1/dvr/segment.ts?token=a%2Fb&auth=secret");
        assert_eq!(rewrite_hls_url(&variant, "//elsewhere.example/segment.ts"), "https://elsewhere.example/segment.ts");
    }

    #[test]
    fn bounded_archive_session_preserves_queries_for_generic_variant_names() {
        let props = RewriteHlsProps {
            secret: &[7; 16],
            base_url: "http://proxy",
            content: "",
            hls_url: "https://provider.example/channel/variant.m3u8?token=secret&auth=value".to_string(),
            target_id: 1,
            virtual_id: 42,
            input_id: 1,
            user_token: Some("m3u-catchup|fp|alice|42|archive|1717200000|3600"),
            origin_provider: None,
            origin_member_vid: None,
            playlist_kind: None,
            rebase: None,
        };
        assert_eq!(
            rewrite_hls_resource_url(&props, "segment.ts", "alice"),
            "https://provider.example/channel/segment.ts?token=secret&auth=value"
        );
        assert_eq!(
            rewrite_hls_resource_url(&props, "https://other.example/segment.ts", "alice"),
            "https://other.example/segment.ts"
        );
        let live = RewriteHlsProps { user_token: None, ..props };
        assert_eq!(
            rewrite_hls_resource_url(&live, "segment.ts", "alice"),
            "https://provider.example/channel/segment.ts?token=secret"
        );
    }

    #[test]
    fn archive_text_in_username_does_not_enable_bounded_archive_queries() {
        let mut props = RewriteHlsProps {
            secret: &[7; 16],
            base_url: "http://proxy",
            content: "",
            hls_url: "https://provider.example/channel/variant.m3u8?token=secret&auth=value".to_string(),
            target_id: 1,
            virtual_id: 42,
            input_id: 1,
            user_token: None,
            origin_provider: None,
            origin_member_vid: None,
            playlist_kind: None,
            rebase: None,
        };
        for (token, username) in [
            ("m3u-catchup|fp|alice|42|archive|42|3600", "alice|42|archive"),
            ("fp|alice|archive|name|42", "alice|archive|name"),
            ("m3u-catchup|fp|alice|archive|name|42|live", "alice|archive|name"),
            ("m3u-catchup|fp|alice|archive|name|42|opaque", "alice|archive|name"),
            ("m3u-catchup|fp|alice|42|archive|invalid|3600", "alice"),
            ("m3u-catchup|fp|alice|42|archive|1717200000|0", "alice"),
            ("m3u-catchup|fp|alice|43|archive|1717200000|3600", "alice"),
            ("m3u-catchup|fp|alice|42|archive|1717200000|3600|unexpected", "alice"),
        ] {
            props.user_token = Some(token);
            assert_eq!(
                rewrite_hls_resource_url(&props, "segment.ts", username),
                "https://provider.example/channel/segment.ts?token=secret",
                "{token}"
            );
        }
        for (token, username) in [
            ("m3u-catchup|fp|alice|archive|name|42|archive|1717200000|3600", "alice|archive|name"),
            ("m3u-catchup|fp|alice|42|archive|1717200000|3600|.m3u8", "alice"),
            ("catchup|fp|alice|42|archive|1717200000|3600", "alice"),
        ] {
            props.user_token = Some(token);
            assert_eq!(
                rewrite_hls_resource_url(&props, "segment.ts", username),
                "https://provider.example/channel/segment.ts?token=secret&auth=value",
                "{token}"
            );
        }
    }

    #[test]
    fn bounded_archive_inherits_query_only_on_same_origin_and_keeps_child_credentials() {
        let base = "https://provider.example/channel/archive-1717200000-3600.m3u8?token=parent&auth=secret";
        assert_eq!(
            rewrite_hls_url(base, "https://provider.example/channel/segment.ts?token=child"),
            "https://provider.example/channel/segment.ts?token=child&auth=secret"
        );
        assert_eq!(rewrite_hls_url(base, "https://other.example/segment.ts"), "https://other.example/segment.ts");
        assert_eq!(
            rewrite_hls_url(base, "https://provider.example:444/segment.ts"),
            "https://provider.example:444/segment.ts"
        );
        assert_eq!(
            rewrite_hls_url(base, "key.bin?AUTH=child"),
            "https://provider.example/channel/key.bin?AUTH=child&token=parent"
        );
        assert_eq!(
            rewrite_hls_url(
                "https://provider.example/channel/archive-1717200000-3600.ts?token=parent&auth=secret",
                "seg.ts"
            ),
            "https://provider.example/channel/seg.ts?token=parent"
        );
    }

    #[test]
    fn rewrite_relative_hls_resource_keeps_its_own_token() {
        let base = "https://cdn.example/hls/channel/index.m3u8?TOKEN=base";

        assert_eq!(
            rewrite_hls_url(base, "child.m3u8?token=child"),
            "https://cdn.example/hls/channel/child.m3u8?token=child"
        );
    }

    #[test]
    fn rewrite_does_not_leak_token_to_cross_origin_resource() {
        let base = "https://cdn.example/hls/channel/index.m3u8?token=secret";

        assert_eq!(rewrite_hls_url(base, "https://media.example/child.m3u8"), "https://media.example/child.m3u8");
        assert_eq!(rewrite_hls_url(base, "//media.example/child.m3u8"), "https://media.example/child.m3u8");
    }

    #[test]
    fn rewrite_hls_url_cases() {
        let cases = [
            (
                "https://cdn.example/hls/channel/index.m3u8?offset=-10752&utcstart=1785072000&useseq=t",
                "variant/playlist.m3u8?offset=-10752&useseq=t",
                "https://cdn.example/hls/channel/variant/playlist.m3u8?offset=-10752&useseq=t&utcstart=1785072000",
            ),
            (
                "https://cdn.example/hls/channel/index.m3u8?utcstart=1785072000&offset=-3600&end=1785075600&duration=3600",
                "variant/playlist.m3u8?offset=-1800",
                "https://cdn.example/hls/channel/variant/playlist.m3u8?offset=-1800&utcstart=1785072000&end=1785075600&duration=3600",
            ),
            (
                "https://cdn.example/hls/channel/index.m3u8?utcstart=1785072000",
                "variant/playlist.m3u8?utc=1785071000",
                "https://cdn.example/hls/channel/variant/playlist.m3u8?utc=1785071000",
            ),
            (
                "https://cdn.example/hls/channel/index.m3u8?start=1785072000",
                "variant/playlist.m3u8",
                "https://cdn.example/hls/channel/variant/playlist.m3u8",
            ),
            (
                "https://cdn.example/hls/channel/index.m3u8?utcstart=1785072000&offset=-3600",
                "segment.ts?sig=abc",
                "https://cdn.example/hls/channel/segment.ts?sig=abc",
            ),
            (
                "https://cdn.example/hls/channel/index.m3u8?utcstart=1785072000&offset=-3600",
                "key.bin?sig=def",
                "https://cdn.example/hls/channel/key.bin?sig=def",
            ),
            (
                "https://cdn.example/hls/channel/index.m3u8?utcstart=1785072000&offset=-3600",
                "init.mp4?sig=ghi",
                "https://cdn.example/hls/channel/init.mp4?sig=ghi",
            ),
            (
                "http://example.com/hls/playlist.m3u8",
                "https://cdn.example.org/video/seg.ts",
                "https://cdn.example.org/video/seg.ts",
            ),
            ("file:///mnt/media/hls/playlist.m3u8", "seg001.ts", "file:///mnt/media/hls/seg001.ts"),
            ("file:///mnt/media/hls/level1/playlist.m3u8", "../seg001.ts", "file:///mnt/media/hls/seg001.ts"),
            (
                "file:///mnt/media/hls/playlist.m3u8?utc=1785072000",
                "child.m3u8",
                "file:///mnt/media/hls/child.m3u8",
            ),
            ("file:///mnt/media/hls/playlist.m3u8", "file:///mnt/other/seg.ts", "file:///mnt/other/seg.ts"),
            ("http://example.com/hls/playlist.m3u8", "seg.ts#t=10", "http://example.com/hls/seg.ts#t=10"),
        ];

        for (base, uri, expected) in cases {
            assert_eq!(rewrite_hls_url(base, uri), expected, "failed for base: {base}, uri: {uri}");
        }
    }

    #[test]
    fn rewrite_absolute_same_origin_url_remains_exact_passthrough() {
        let base = "https://cdn.example/hls/channel/index.m3u8?utcstart=1785072000&offset=-3600";
        let reference = "https://cdn.example/hls/channel/segment.ts?sig=a%2Fb&token=x+y";

        assert!(matches!(rewrite_hls_url(base, reference), std::borrow::Cow::Borrowed(_)));
        assert_eq!(rewrite_hls_url(base, reference), reference);
    }

    #[test]
    fn rewrite_hls_without_user_token_keeps_segment_urls() {
        let mut user = ProxyUserCredentials::default();
        user.username = "u".to_string();
        user.password = "p".to_string();
        let secret = [7u8; 16];
        let props = RewriteHlsProps {
            secret: &secret,
            base_url: "http://proxy",
            content: "#EXTM3U\nsegment.ts",
            hls_url: "http://origin/live/main.m3u8".to_string(),
            target_id: 9,
            virtual_id: 101,
            input_id: 11,
            user_token: None,
            origin_provider: None,
            origin_member_vid: None,
            playlist_kind: None,
            rebase: None,
        };

        let rewritten = rewrite_hls(&user, &props);
        let segment_line = rewritten
            .lines()
            .find(|line| line.contains(&format!("/{HLS_PREFIX}/")))
            .expect("rewritten playlist should contain a segment URL");
        assert!(segment_line.contains("/hls/u/p/9/11/101/"));
        let token = segment_line.rsplit('/').next().expect("rewritten hls segment URL should include token");
        let decoded =
            get_hls_session_token_and_url_from_token(&secret, token).expect("rewritten hls token should decode");

        assert!(decoded.session_token.is_none());
        assert_eq!(decoded.url, "http://origin/live/segment.ts");
    }

    const SECRET: [u8; 16] = [7u8; 16];

    fn decode(token: &str) -> HlsResourceToken {
        get_hls_session_token_and_url_from_token(&SECRET, token).expect("token should decode")
    }

    fn test_user() -> ProxyUserCredentials {
        let mut user = ProxyUserCredentials::default();
        user.username = "u".to_string();
        user.password = "p".to_string();
        user
    }

    fn rewrite_props<'a>(content: &'a str, user_token: Option<&'a str>) -> RewriteHlsProps<'a> {
        RewriteHlsProps {
            secret: &SECRET,
            base_url: "http://proxy",
            content,
            hls_url: "http://origin/live/main.m3u8".to_string(),
            target_id: 9,
            virtual_id: 101,
            input_id: 11,
            user_token,
            origin_provider: Some("provider_a"),
            origin_member_vid: None,
            playlist_kind: None,
            rebase: None,
        }
    }

    fn token_of_uri(uri: &str) -> HlsResourceToken {
        decode(uri.rsplit('/').next().expect("uri should contain a token"))
    }

    fn uri_attribute(line: &str) -> &str {
        let start = line.find("URI=\"").expect("line should contain URI attribute") + 5;
        let end = line[start..].find('"').expect("URI attribute should be closed") + start;
        &line[start..end]
    }

    fn has_extension(path: &str, extension: &str) -> bool {
        std::path::Path::new(path).extension().is_some_and(|ext| ext == extension)
    }

    #[test]
    fn resource_token_round_trips_four_fields() {
        let manifest = HlsResourceKind::Manifest(HlsManifestSource::Entry);
        let token =
            create_hls_resource_token(&SECRET, Some("session"), "http://a/x.m3u8", Some(manifest), Some("p1"), None);
        assert_eq!(
            decode(&token),
            HlsResourceToken {
                session_token: Some("session".to_string()),
                url: "http://a/x.m3u8".to_string(),
                kind: Some(manifest),
                origin_provider: Some("p1".to_string()),
                origin_member_vid: None,
            }
        );

        let token =
            create_hls_resource_token(&SECRET, None, "http://a/seg.ts", Some(HlsResourceKind::Media), None, None);
        let decoded = decode(&token);
        assert_eq!(decoded.session_token, None);
        assert_eq!(decoded.origin_provider, None);
        assert_eq!(decoded.kind, Some(HlsResourceKind::Media));
        assert_eq!(decoded.url, "http://a/seg.ts");

        let token = create_hls_resource_token(
            &SECRET,
            Some("s"),
            "http://a/c.m3u8",
            Some(HlsResourceKind::Manifest(HlsManifestSource::Child)),
            None,
            None,
        );
        assert_eq!(decode(&token).kind, Some(HlsResourceKind::Manifest(HlsManifestSource::Child)));
    }

    #[test]
    fn resource_token_round_trips_origin_member_and_keeps_legacy_tokens() {
        let child = Some(HlsResourceKind::Manifest(HlsManifestSource::Child));
        let token = create_hls_resource_token(&SECRET, Some("s"), "http://a/c.m3u8", child, Some("p1"), Some(42));
        let decoded = decode(&token);
        assert_eq!(decoded.origin_provider.as_deref(), Some("p1"));
        assert_eq!(decoded.origin_member_vid, Some(42));

        let sep = TOKEN_SEPARATOR_STR;
        let legacy = seal_hls_resource_url(&SECRET, &format!("s{sep}http://a/c.m3u8{sep}mc{sep}p1"));
        let decoded = decode(&format!("{legacy}.m3u8"));
        assert_eq!(decoded.origin_provider.as_deref(), Some("p1"));
        assert_eq!(decoded.origin_member_vid, None);
    }

    #[test]
    fn resource_token_decodes_legacy_and_rejects_three_fields() {
        let sep = TOKEN_SEPARATOR_STR;
        let two = seal_hls_resource_url(&SECRET, &format!("session{sep}http://a/seg.ts"));
        let decoded = decode(&format!("{two}.ts"));
        assert_eq!(decoded.session_token.as_deref(), Some("session"));
        assert_eq!(decoded.url, "http://a/seg.ts");
        assert_eq!(decoded.kind, None);

        let one = seal_hls_resource_url(&SECRET, "http://a/seg.ts");
        let decoded = decode(&one);
        assert_eq!(decoded.session_token, None);
        assert_eq!(decoded.url, "http://a/seg.ts");

        let unknown = seal_hls_resource_url(&SECRET, &format!("s{sep}http://a/x{sep}zz{sep}"));
        assert_eq!(decode(&unknown).kind, None);

        let three = seal_hls_resource_url(&SECRET, &format!("s{sep}http://a/x{sep}m"));
        assert!(get_hls_session_token_and_url_from_token(&SECRET, &three).is_none());
    }

    #[test]
    fn manifest_tokens_always_end_in_m3u8() {
        let manifest = Some(HlsResourceKind::Manifest(HlsManifestSource::Entry));
        let ts =
            create_hls_resource_token(&SECRET, Some("s"), "http://a/timeshift_abs-1.ts?utc=1", manifest, None, None);
        assert!(has_extension(&ts, "m3u8"), "{ts}");
        let bare = create_hls_resource_token(&SECRET, Some("s"), "http://a/play/1234", manifest, None, None);
        assert!(has_extension(&bare, "m3u8"), "{bare}");
        assert!(decode(&bare).is_manifest());
        let media =
            create_hls_resource_token(&SECRET, Some("s"), "http://a/seg.ts", Some(HlsResourceKind::Media), None, None);
        assert!(has_extension(&media, "ts"), "{media}");
        let media_m3u8 =
            create_hls_resource_token(&SECRET, Some("s"), "http://a/x.m3u8", Some(HlsResourceKind::Media), None, None);
        assert!(!decode(&media_m3u8).is_manifest());
        let legacy = seal_hls_resource_url(&SECRET, "http://a/x.m3u8");
        assert!(decode(&legacy).is_manifest());
    }

    #[test]
    fn classify_hls_playlist_kinds() {
        assert_eq!(classify_hls_playlist("#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=1\nv.m3u8"), HlsPlaylistKind::Master);
        assert_eq!(classify_hls_playlist("#EXTM3U\n#EXT-X-I-FRAME-STREAM-INF:URI=\"i.m3u8\""), HlsPlaylistKind::Master);
        assert_eq!(
            classify_hls_playlist("#EXTM3U\n#EXT-X-TARGETDURATION:6\n#EXTINF:6,\nseg.ts"),
            HlsPlaylistKind::Media
        );
        assert_eq!(
            classify_hls_playlist("#EXTM3U\r\n#EXT-X-TARGETDURATION:6\r\n#EXTINF:6,\r\nseg.ts\r\n"),
            HlsPlaylistKind::Media
        );
        assert_eq!(classify_hls_playlist("\u{FEFF}#EXTM3U\n#EXTINF:6,\nseg.ts"), HlsPlaylistKind::Media);
        assert_eq!(classify_hls_playlist("\n\n  \n#EXTM3U\n#EXTINF:6,\nseg.ts"), HlsPlaylistKind::Media);
        assert_eq!(
            classify_hls_playlist("#EXTM3U\n#EXTINF:-1,Channel #EXT-X-STREAM-INF Test\nseg.ts"),
            HlsPlaylistKind::Media
        );
        assert_eq!(classify_hls_playlist("#EXTM3U x-tvg-url=\"a\"\n#EXTINF:6,\nseg.ts"), HlsPlaylistKind::Media);
        assert_eq!(
            classify_hls_playlist("#EXTM3U\n#EXTINF:-1,\nhttp://cdn.example/chunklist.m3u8?token=a"),
            HlsPlaylistKind::Master
        );
        assert_eq!(classify_hls_playlist(""), HlsPlaylistKind::Invalid);
        assert_eq!(classify_hls_playlist("<html><body>error</body></html>"), HlsPlaylistKind::Invalid);
        assert_eq!(classify_hls_playlist("{\"error\":1}"), HlsPlaylistKind::Invalid);
        assert_eq!(classify_hls_playlist("#EXTM3U\n#EXT-X-VERSION:3"), HlsPlaylistKind::Invalid);
    }

    #[test]
    fn rewrite_hls_strips_bom_before_rewriting() {
        let user = test_user();
        let rewritten = rewrite_hls(&user, &rewrite_props("\u{FEFF}#EXTM3U\n#EXTINF:6,\nseg.ts", Some("s")));
        assert!(rewritten.starts_with("#EXTM3U"), "{rewritten}");
        let tag_lines_rewritten =
            rewritten.lines().filter(|line| line.contains("#EXT") && line.contains("/hls/")).count();
        assert_eq!(tag_lines_rewritten, 0);
    }

    #[test]
    fn rewrite_hls_master_assigns_manifest_child_kinds() {
        let user = test_user();
        let content = "#EXTM3U\n\
            #EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=\"aud\",NAME=\"en\",URI=\"tracks-a1/index.fmp4.m3u8\"\n\
            #EXT-X-I-FRAME-STREAM-INF:BANDWIDTH=1,URI=\"iframe.m3u8\"\n\
            #EXT-X-SESSION-KEY:METHOD=AES-128,URI=\"key.bin\"\n\
            #EXT-X-UNKNOWN-TAG:URI=\"other.bin\"\n\
            #EXT-X-STREAM-INF:BANDWIDTH=1,AUDIO=\"aud\"\n\
            tracks-v1/index.fmp4.m3u8";
        let rewritten = rewrite_hls(&user, &rewrite_props(content, Some("s")));
        let child = Some(HlsResourceKind::Manifest(HlsManifestSource::Child));
        let line = |prefix: &str| rewritten.lines().find(|line| line.starts_with(prefix)).expect(prefix).to_string();
        assert_eq!(token_of_uri(uri_attribute(&line("#EXT-X-MEDIA"))).kind, child);
        assert_eq!(token_of_uri(uri_attribute(&line("#EXT-X-I-FRAME-STREAM-INF"))).kind, child);
        assert_eq!(token_of_uri(uri_attribute(&line("#EXT-X-SESSION-KEY"))).kind, Some(HlsResourceKind::Media));
        assert_eq!(token_of_uri(uri_attribute(&line("#EXT-X-UNKNOWN-TAG"))).kind, None);
        let variant = token_of_uri(&line("http://proxy/hls/"));
        assert_eq!(variant.kind, child);
        assert_eq!(variant.origin_provider.as_deref(), Some("provider_a"));
        assert_eq!(variant.session_token.as_deref(), Some("s"));
        assert!(line("#EXT-X-MEDIA").contains(".m3u8\""));
    }

    #[test]
    fn rewrite_hls_seals_the_origin_member_into_child_tokens() {
        let user = test_user();
        let content = "#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=1\ntracks-v1/index.m3u8";
        let group_props = RewriteHlsProps { origin_member_vid: Some(77), ..rewrite_props(content, Some("s")) };
        let rewritten = rewrite_hls(&user, &group_props);
        let variant =
            token_of_uri(rewritten.lines().find(|line| line.starts_with("http://proxy/hls/")).expect("variant uri"));
        assert_eq!(variant.origin_member_vid, Some(77));
        assert_eq!(variant.origin_provider.as_deref(), Some("provider_a"));

        // Without a member (non-group session) the token stays provider-only.
        let plain = rewrite_hls(&user, &rewrite_props(content, Some("s")));
        let variant =
            token_of_uri(plain.lines().find(|line| line.starts_with("http://proxy/hls/")).expect("variant uri"));
        assert_eq!(variant.origin_member_vid, None);
    }

    #[test]
    fn rewrite_hls_media_assigns_media_kinds() {
        let user = test_user();
        let content = "#EXTM3U\n#EXT-X-TARGETDURATION:6\n\
            #EXT-X-MAP:URI=\"init-1.hls.mp4\"\n\
            #EXT-X-KEY:METHOD=AES-128,URI=\"key.bin\"\n\
            #EXTINF:6,\nseg-1.m4s";
        let rewritten = rewrite_hls(&user, &rewrite_props(content, Some("s")));
        for prefix in ["#EXT-X-MAP", "#EXT-X-KEY"] {
            let line = rewritten.lines().find(|line| line.starts_with(prefix)).expect(prefix);
            assert_eq!(token_of_uri(uri_attribute(line)).kind, Some(HlsResourceKind::Media), "{prefix}");
        }
        let segment = rewritten.lines().find(|line| line.starts_with("http://proxy/hls/")).expect("segment");
        assert_eq!(token_of_uri(segment).kind, Some(HlsResourceKind::Media));
    }

    #[test]
    fn rewrite_hls_serves_low_latency_playlist_as_regular_hls() {
        let content = "#EXTM3U\n#EXT-X-TARGETDURATION:2\n\
            #EXT-X-SERVER-CONTROL:CAN-BLOCK-RELOAD=YES,PART-HOLD-BACK=0.75,HOLD-BACK=6,CAN-SKIP-UNTIL=12\n\
            #EXT-X-PART-INF:PART-TARGET=0.25\n\
            #EXT-X-PART:DURATION=0.25,URI=\"part1.m4s\",INDEPENDENT=YES\n\
            #EXTINF:2,\nseg-1.m4s\n\
            #EXT-X-PRELOAD-HINT:TYPE=PART,URI=\"part2.m4s\"\n\
            #EXT-X-RENDITION-REPORT:URI=\"other.m3u8\",LAST-MSN=1,LAST-PART=0";
        let rewritten = rewrite_hls(&test_user(), &rewrite_props(content, Some("s")));
        let tags = rewritten.lines().filter(|line| line.starts_with('#')).collect::<Vec<_>>();
        assert_eq!(tags, ["#EXTM3U", "#EXT-X-TARGETDURATION:2", "#EXT-X-SERVER-CONTROL:HOLD-BACK=6", "#EXTINF:2,"]);
        assert_eq!(rewritten.lines().filter(|line| line.starts_with("http://proxy/hls/")).count(), 1);
    }

    #[test]
    fn rewrite_hls_keeps_delta_playlist_skip_and_sequence() {
        let content = "#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXT-X-MEDIA-SEQUENCE:100\n\
            #EXT-X-SERVER-CONTROL:CAN-SKIP-UNTIL=12,HOLD-BACK=6\n\
            #EXT-X-SKIP:SKIPPED-SEGMENTS=3\n#EXTINF:2,\nseg-103.ts";
        let rewritten = rewrite_hls(&test_user(), &rewrite_props(content, Some("s")));
        let tags = rewritten.lines().filter(|line| line.starts_with('#')).collect::<Vec<_>>();
        assert_eq!(
            tags,
            [
                "#EXTM3U",
                "#EXT-X-TARGETDURATION:2",
                "#EXT-X-MEDIA-SEQUENCE:100",
                "#EXT-X-SERVER-CONTROL:HOLD-BACK=6",
                "#EXT-X-SKIP:SKIPPED-SEGMENTS=3",
                "#EXTINF:2,"
            ]
        );
    }

    #[test]
    fn strip_low_latency_hls_tag_drops_server_control_without_hold_back() {
        assert_eq!(
            super::strip_low_latency_hls_tag("#EXT-X-SERVER-CONTROL:CAN-BLOCK-RELOAD=YES,PART-HOLD-BACK=1"),
            None
        );
        assert_eq!(super::strip_low_latency_hls_tag("#EXTINF:2,").as_deref(), Some("#EXTINF:2,"));
    }

    #[test]
    fn rewrite_hls_nested_chunklist_is_manifest_child() {
        let rewritten = rewrite_hls(&test_user(), &rewrite_props("#EXTM3U\n#EXTINF:-1,\nchunklist.m3u8", Some("s")));
        let line = rewritten.lines().find(|line| line.starts_with("http://proxy/hls/")).expect("chunklist");
        assert_eq!(token_of_uri(line).kind, Some(HlsResourceKind::Manifest(HlsManifestSource::Child)));
    }

    #[test]
    fn build_hls_resource_uri_format() {
        assert_eq!(
            super::build_hls_resource_uri("http://proxy", &test_user(), 9, 11, 101, "tok.m3u8"),
            "http://proxy/hls/u/p/9/11/101/tok.m3u8"
        );
    }

    #[test]
    fn rebase_continues_media_sequence_and_inserts_discontinuity_once() {
        let user = test_user();
        let content =
            "#EXTM3U\n#EXT-X-VERSION:3\n#EXT-X-TARGETDURATION:4\n#EXT-X-MEDIA-SEQUENCE:5000\n#EXTINF:4.0,\n5000.ts\n#EXTINF:4.0,\n5001.ts\n";
        let props = RewriteHlsProps {
            rebase: Some(HlsMediaSequenceRebase {
                media_sequence: 7,
                insert_discontinuity: true,
                discontinuity_sequence: 2,
            }),
            ..rewrite_props(content, Some("s"))
        };
        let rewritten = rewrite_hls(&user, &props);
        assert!(rewritten.lines().any(|line| line == "#EXT-X-MEDIA-SEQUENCE:7"), "{rewritten}");
        assert_eq!(rewritten.lines().filter(|line| *line == "#EXT-X-DISCONTINUITY").count(), 1, "{rewritten}");
        assert!(rewritten.lines().any(|line| line == "#EXT-X-DISCONTINUITY-SEQUENCE:2"), "{rewritten}");
        let mut saw_discontinuity = false;
        for line in rewritten.lines() {
            if line == "#EXT-X-DISCONTINUITY" {
                saw_discontinuity = true;
            } else if !line.starts_with('#') {
                assert!(saw_discontinuity, "the first segment must follow the discontinuity: {rewritten}");
                break;
            }
        }
        assert!(saw_discontinuity, "{rewritten}");
    }

    #[test]
    fn rebase_rewrites_existing_discontinuity_sequence() {
        let user = test_user();
        let content =
            "#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXT-X-MEDIA-SEQUENCE:5000\n#EXT-X-DISCONTINUITY-SEQUENCE:1\n#EXTINF:4.0,\n5000.ts\n";
        let props = RewriteHlsProps {
            rebase: Some(HlsMediaSequenceRebase {
                media_sequence: 9,
                insert_discontinuity: true,
                discontinuity_sequence: 3,
            }),
            ..rewrite_props(content, Some("s"))
        };
        let rewritten = rewrite_hls(&user, &props);
        assert!(rewritten.lines().any(|line| line == "#EXT-X-MEDIA-SEQUENCE:9"), "{rewritten}");
        assert!(rewritten.lines().any(|line| line == "#EXT-X-DISCONTINUITY-SEQUENCE:3"), "{rewritten}");
        assert_eq!(
            rewritten.lines().filter(|line| line.starts_with("#EXT-X-DISCONTINUITY-SEQUENCE:")).count(),
            1,
            "{rewritten}"
        );
    }

    #[test]
    fn rebase_rewrites_discontinuity_sequence_without_discontinuity() {
        let user = test_user();
        let content =
            "#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXT-X-MEDIA-SEQUENCE:5000\n#EXT-X-DISCONTINUITY-SEQUENCE:1\n#EXTINF:4.0,\n5000.ts\n";
        let props = RewriteHlsProps {
            rebase: Some(HlsMediaSequenceRebase {
                media_sequence: 9,
                insert_discontinuity: false,
                discontinuity_sequence: 3,
            }),
            ..rewrite_props(content, Some("s"))
        };
        let rewritten = rewrite_hls(&user, &props);
        assert!(rewritten.lines().any(|line| line == "#EXT-X-MEDIA-SEQUENCE:9"), "{rewritten}");
        assert!(
            rewritten.lines().any(|line| line == "#EXT-X-DISCONTINUITY-SEQUENCE:3"),
            "the tracked discontinuity sequence must be emitted on every rebased poll: {rewritten}"
        );
        assert!(!rewritten.lines().any(|line| line == "#EXT-X-DISCONTINUITY"), "{rewritten}");
    }

    #[test]
    fn rebase_emits_media_sequence_and_discontinuity_sequence_when_absent() {
        let user = test_user();
        let content =
            "#EXTM3U\n#EXT-X-VERSION:3\n#EXT-X-TARGETDURATION:4\n#EXTINF:4.0,\nseg.ts\n#EXTINF:4.0,\nseg2.ts\n";
        let props = RewriteHlsProps {
            rebase: Some(HlsMediaSequenceRebase {
                media_sequence: 11,
                insert_discontinuity: false,
                discontinuity_sequence: 4,
            }),
            ..rewrite_props(content, Some("s"))
        };
        let rewritten = rewrite_hls(&user, &props);
        assert!(rewritten.lines().any(|line| line == "#EXT-X-MEDIA-SEQUENCE:11"), "{rewritten}");
        assert!(rewritten.lines().any(|line| line == "#EXT-X-DISCONTINUITY-SEQUENCE:4"), "{rewritten}");
        assert!(!rewritten.lines().any(|line| line == "#EXT-X-DISCONTINUITY"), "{rewritten}");
    }

    #[test]
    fn rebase_places_discontinuity_before_the_first_extinf() {
        let user = test_user();
        let content = "#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXT-X-MEDIA-SEQUENCE:5000\n#EXTINF:4.0,\n5000.ts\n";
        let props = RewriteHlsProps {
            rebase: Some(HlsMediaSequenceRebase {
                media_sequence: 9,
                insert_discontinuity: true,
                discontinuity_sequence: 2,
            }),
            ..rewrite_props(content, Some("s"))
        };
        let rewritten = rewrite_hls(&user, &props);
        let lines: Vec<&str> = rewritten.lines().collect();
        let discontinuity = lines.iter().position(|line| *line == "#EXT-X-DISCONTINUITY").expect("discontinuity");
        let extinf = lines.iter().position(|line| line.starts_with("#EXTINF")).expect("extinf");
        assert!(discontinuity < extinf, "discontinuity must precede the segment's #EXTINF: {rewritten}");
    }

    fn rebase_with(
        media_sequence: u64,
        insert_discontinuity: bool,
        discontinuity_sequence: u64,
    ) -> HlsMediaSequenceRebase {
        HlsMediaSequenceRebase { media_sequence, insert_discontinuity, discontinuity_sequence }
    }

    #[test]
    fn rebase_emits_discontinuity_sequence_before_a_leading_discontinuity_tag() {
        let user = test_user();
        let content = "#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXT-X-MEDIA-SEQUENCE:5000\n#EXT-X-DISCONTINUITY\n#EXTINF:4.0,\n5000.ts\n";
        let props = RewriteHlsProps { rebase: Some(rebase_with(9, false, 2)), ..rewrite_props(content, Some("s")) };
        let rewritten = rewrite_hls(&user, &props);
        let lines: Vec<&str> = rewritten.lines().collect();
        let sequence = lines.iter().position(|line| *line == "#EXT-X-DISCONTINUITY-SEQUENCE:2").expect("sequence");
        let discontinuity = lines.iter().position(|line| *line == "#EXT-X-DISCONTINUITY").expect("discontinuity");
        assert!(sequence < discontinuity, "the sequence must precede the first discontinuity: {rewritten}");
        assert_eq!(lines.iter().filter(|line| line.starts_with("#EXT-X-DISCONTINUITY-SEQUENCE:")).count(), 1);
    }

    #[test]
    fn rebase_synthetic_discontinuity_follows_the_sequence_before_a_leading_upstream_tag() {
        let user = test_user();
        let content = "#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXT-X-DISCONTINUITY\n#EXTINF:4.0,\n5000.ts\n";
        let props = RewriteHlsProps { rebase: Some(rebase_with(9, true, 2)), ..rewrite_props(content, Some("s")) };
        let rewritten = rewrite_hls(&user, &props);
        let lines: Vec<&str> = rewritten.lines().collect();
        let media = lines.iter().position(|line| *line == "#EXT-X-MEDIA-SEQUENCE:9").expect("media sequence");
        let sequence = lines.iter().position(|line| *line == "#EXT-X-DISCONTINUITY-SEQUENCE:2").expect("sequence");
        let first_discontinuity = lines.iter().position(|line| *line == "#EXT-X-DISCONTINUITY").expect("discontinuity");
        assert!(media < first_discontinuity && sequence < first_discontinuity, "{rewritten}");
    }

    fn key_lines(rewritten: &str) -> Vec<&str> {
        rewritten.lines().filter(|line| line.starts_with("#EXT-X-KEY")).collect()
    }

    #[test]
    fn rebase_pins_implicit_aes_iv_after_skipped_segments_of_a_delta_playlist() {
        let content = "#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXT-X-MEDIA-SEQUENCE:5000\n\
            #EXT-X-SKIP:RECENTLY-REMOVED-DATERANGES=\"ad-1\tad-2,SKIPPED-SEGMENTS=9,ad-3\",SKIPPED-SEGMENTS=3\n\
            #EXT-X-KEY:METHOD=AES-128,URI=\"key.bin\"\n#EXTINF:4.0,\n5003.ts\n#EXTINF:4.0,\n5004.ts\n";
        let props = RewriteHlsProps { rebase: Some(rebase_with(7, false, 0)), ..rewrite_props(content, Some("s")) };
        let rewritten = rewrite_hls(&test_user(), &props);
        let keys = key_lines(&rewritten);
        assert_eq!(keys.len(), 2, "{rewritten}");
        assert!(keys[0].ends_with(&format!(",IV=0x{:032X}", 5003)), "{}", keys[0]);
        assert!(keys[1].ends_with(&format!(",IV=0x{:032X}", 5004)), "{}", keys[1]);
        assert!(rewritten.contains(",SKIPPED-SEGMENTS=3"), "{rewritten}");
    }

    #[test]
    fn skipped_segments_ignores_commas_and_tabs_in_quoted_dateranges() {
        let content = "#EXTM3U\n#EXT-X-MEDIA-SEQUENCE:5000\n\
            #EXT-X-SKIP:RECENTLY-REMOVED-DATERANGES=\"ad-1\tad-2,SKIPPED-SEGMENTS=9,ad-3\",SKIPPED-SEGMENTS=3\n";
        assert_eq!(super::media_playlist_skipped_segments(content), 3);
    }

    #[test]
    fn rebase_pins_implicit_aes_iv_to_the_upstream_sequence() {
        let user = test_user();
        let content = "#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXT-X-MEDIA-SEQUENCE:5000\n\
            #EXT-X-KEY:METHOD=AES-128,URI=\"key.bin\"\n#EXTINF:4.0,\n5000.ts\n#EXTINF:4.0,\n5001.ts\n";
        let props = RewriteHlsProps { rebase: Some(rebase_with(7, false, 0)), ..rewrite_props(content, Some("s")) };
        let rewritten = rewrite_hls(&user, &props);
        let keys = key_lines(&rewritten);
        assert_eq!(keys.len(), 2, "{rewritten}");
        assert!(keys[0].ends_with(&format!(",IV=0x{:032X}", 5000)), "{}", keys[0]);
        assert!(keys[1].ends_with(&format!(",IV=0x{:032X}", 5001)), "{}", keys[1]);
        assert!(keys[0].starts_with("#EXT-X-KEY:METHOD=AES-128,URI=\"http://proxy/hls/"), "{}", keys[0]);
        // each pinned key stays in front of its own segment
        let lines: Vec<&str> = rewritten.lines().collect();
        let first_key = lines.iter().position(|line| line.starts_with("#EXT-X-KEY")).expect("key");
        let first_extinf = lines.iter().position(|line| line.starts_with("#EXTINF")).expect("extinf");
        let first_segment = lines.iter().position(|line| line.starts_with("http://proxy/hls/")).expect("segment");
        assert!(first_key < first_extinf && first_extinf < first_segment, "{rewritten}");
    }

    #[test]
    fn rebase_keeps_explicit_iv_none_and_unchanged_sequence_keys_untouched() {
        let user = test_user();
        let explicit = "#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXT-X-MEDIA-SEQUENCE:5000\n\
            #EXT-X-KEY:METHOD=AES-128,URI=\"key.bin\",IV=0x00000000000000000000000000000009\n#EXTINF:4.0,\n5000.ts\n";
        let none = "#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXT-X-MEDIA-SEQUENCE:5000\n#EXT-X-KEY:METHOD=NONE\n#EXTINF:4.0,\n5000.ts\n";
        let implicit = "#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXT-X-MEDIA-SEQUENCE:5000\n\
            #EXT-X-KEY:METHOD=AES-128,URI=\"key.bin\"\n#EXTINF:4.0,\n5000.ts\n";
        for (content, media_sequence, expected_keys) in [(explicit, 7, 1), (none, 7, 1), (implicit, 5000, 1)] {
            let props = RewriteHlsProps {
                rebase: Some(rebase_with(media_sequence, true, 1)),
                ..rewrite_props(content, Some("s"))
            };
            let rewritten = rewrite_hls(&user, &props);
            let keys = key_lines(&rewritten);
            assert_eq!(keys.len(), expected_keys, "{rewritten}");
            if content == implicit {
                assert!(!keys[0].contains("IV="), "{}", keys[0]);
            }
            if content == explicit {
                assert_eq!(keys[0].matches("IV=").count(), 1, "{}", keys[0]);
            }
        }
    }

    #[test]
    fn rebase_tracks_the_active_implicit_key_across_key_changes() {
        let user = test_user();
        let content = "#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXT-X-MEDIA-SEQUENCE:100\n\
            #EXT-X-KEY:METHOD=SAMPLE-AES,URI=\"k1.bin\",KEYFORMAT=\"identity\"\n#EXTINF:4,\na.ts\n\
            #EXT-X-KEY:METHOD=NONE\n#EXTINF:4,\nb.ts\n\
            #EXT-X-KEY:METHOD=AES-128,URI=\"k2.bin\"\n#EXTINF:4,\nc.ts\n";
        let props = RewriteHlsProps { rebase: Some(rebase_with(7, false, 0)), ..rewrite_props(content, Some("s")) };
        let rewritten = rewrite_hls(&user, &props);
        let keys = key_lines(&rewritten);
        assert_eq!(keys.len(), 3, "{rewritten}");
        assert!(
            keys[0].starts_with("#EXT-X-KEY:METHOD=SAMPLE-AES") && keys[0].ends_with(&format!(",IV=0x{:032X}", 100))
        );
        assert_eq!(keys[1], "#EXT-X-KEY:METHOD=NONE");
        assert!(keys[2].starts_with("#EXT-X-KEY:METHOD=AES-128") && keys[2].ends_with(&format!(",IV=0x{:032X}", 102)));
    }

    #[test]
    fn rebase_ignores_non_identity_drm_keyformats() {
        let user = test_user();
        let content = "#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXT-X-MEDIA-SEQUENCE:100\n\
            #EXT-X-KEY:METHOD=SAMPLE-AES,URI=\"skd://drm.example.com\",KEYFORMAT=\"com.apple.streamingkeydelivery\"\n\
            #EXTINF:4,\na.ts\n";
        let props = RewriteHlsProps { rebase: Some(rebase_with(7, false, 0)), ..rewrite_props(content, Some("s")) };
        let rewritten = rewrite_hls(&user, &props);
        let keys = key_lines(&rewritten);
        assert_eq!(keys.len(), 1, "{rewritten}");
        assert!(!keys[0].contains("IV="), "{}", keys[0]);
        assert!(keys[0].contains("com.apple.streamingkeydelivery"), "{}", keys[0]);
    }

    #[test]
    fn rebase_pins_implicit_key_on_bare_segment_without_extinf() {
        let user = test_user();
        let content = "#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXT-X-MEDIA-SEQUENCE:50\n\
            #EXT-X-KEY:METHOD=AES-128,URI=\"key.bin\"\n50.ts\n";
        let props = RewriteHlsProps { rebase: Some(rebase_with(5, false, 0)), ..rewrite_props(content, Some("s")) };
        let rewritten = rewrite_hls(&user, &props);
        let keys = key_lines(&rewritten);
        assert_eq!(keys.len(), 1, "{rewritten}");
        assert!(keys[0].ends_with(&format!(",IV=0x{:032X}", 50)), "{}", keys[0]);
    }

    #[test]
    fn rebase_rewrites_existing_discontinuity_sequence_before_discontinuity() {
        let user = test_user();
        let content = "#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXT-X-MEDIA-SEQUENCE:5000\n\
            #EXT-X-DISCONTINUITY-SEQUENCE:1\n#EXT-X-DISCONTINUITY\n#EXTINF:4.0,\n5000.ts\n";
        let props = RewriteHlsProps { rebase: Some(rebase_with(9, false, 4)), ..rewrite_props(content, Some("s")) };
        let rewritten = rewrite_hls(&user, &props);
        let lines: Vec<&str> = rewritten.lines().collect();
        let sequence = lines.iter().position(|line| *line == "#EXT-X-DISCONTINUITY-SEQUENCE:4").expect("sequence");
        let discontinuity = lines.iter().position(|line| *line == "#EXT-X-DISCONTINUITY").expect("discontinuity");
        assert!(sequence < discontinuity, "sequence must precede discontinuity: {rewritten}");
        assert_eq!(lines.iter().filter(|line| line.starts_with("#EXT-X-DISCONTINUITY-SEQUENCE:")).count(), 1);
    }

    #[test]
    fn rebase_none_keeps_playlist_byte_identical() {
        let user = test_user();
        let content =
            "#EXTM3U\n#EXT-X-VERSION:3\n#EXT-X-TARGETDURATION:6\n#EXT-X-MEDIA-SEQUENCE:12\n#EXTINF:6,\nseg.ts\n";
        let without = rewrite_hls(&user, &rewrite_props(content, None));
        let with_none = rewrite_hls(&user, &RewriteHlsProps { rebase: None, ..rewrite_props(content, None) });
        assert_eq!(without, with_none);
        assert!(with_none.lines().any(|line| line == "#EXT-X-MEDIA-SEQUENCE:12"), "{with_none}");
        assert!(!with_none.lines().any(|line| line == "#EXT-X-DISCONTINUITY"), "{with_none}");
    }

    #[test]
    fn media_playlist_sequence_and_segment_count_helpers() {
        let content = "#EXTM3U\n#EXT-X-MEDIA-SEQUENCE:42\n#EXTINF:6,\na.ts\n#EXTINF:6,\nb.ts\n";
        assert_eq!(media_playlist_media_sequence(content), Some(42));
        assert_eq!(media_playlist_segment_count(content), 2);
        assert_eq!(media_playlist_media_sequence("#EXTM3U\n#EXTINF:6,\na.ts"), None);
        assert_eq!(media_playlist_segment_count("#EXTM3U\n#EXT-X-VERSION:3"), 0);
        assert_eq!(
            media_playlist_discontinuity_sequence("#EXTM3U\n#EXT-X-DISCONTINUITY-SEQUENCE:3\n#EXTINF:6,\na.ts"),
            Some(3)
        );
        assert_eq!(media_playlist_discontinuity_sequence(content), None);
    }
}
