//! Lyrics endpoints and the `.lrc` parser.
//!
//! `getLyrics` answers plain text from embedded lyrics or the `.lrc`
//! sidecar. `getLyricsBySongId` answers structured lines: synced
//! lines with millisecond starts from the sidecar, unsynced lines
//! from the embedded text. Sidecar reads cap at 1 MiB.

use super::{
    media::{checked_track_file, storage_for},
    response::{SubsonicError, SubsonicResult},
    SubsonicRequest,
};
use crate::api::model::{AppState, MusicView};
use serde::Serialize;
use serde_json::Value;
use shared::utils::deunicode_string;
use std::sync::Arc;
use tokio::io::AsyncReadExt;
use tuliprox_library::library::{
    music_index::{MusicIndex, MusicTrack, MusicTrackTags},
    MediaMetadata,
};

const LYRICS_READ_CAP: u64 = 1024 * 1024;
const UNKNOWN_LANG: &str = "xxx";

#[derive(Debug, Clone, PartialEq)]
pub struct LrcLine {
    pub start_ms: i64,
    pub value: String,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct ParsedLrc {
    pub offset_ms: i64,
    pub artist: Option<String>,
    pub title: Option<String>,
    pub lines: Vec<LrcLine>,
}

/// Expanded-output budget of one parse: a crafted tag list must not
/// allocate far more than the input holds.
const EXPANDED_BYTE_BUDGET: usize = 2 * 1024 * 1024;
const EXPANDED_LINE_CAP: usize = 10_000;

struct ExpansionBudget {
    bytes: usize,
    lines: usize,
}

/// Parses `.lrc` text. Timestamp tags give one line each, metadata
/// tags keep artist, title and offset, other tags and malformed
/// lines are dropped. Lines come back sorted by start time.
/// Expansion stops at the byte budget and the line cap.
pub fn parse_lrc(text: &str) -> ParsedLrc {
    let mut parsed = ParsedLrc::default();
    let text = text.strip_prefix('\u{FEFF}').unwrap_or(text);
    let mut budget = ExpansionBudget { bytes: 0, lines: 0 };
    for raw_line in text.lines() {
        if !parse_lrc_line(raw_line, &mut parsed, &mut budget) {
            break;
        }
    }
    parsed.lines.sort_by_key(|line| line.start_ms);
    parsed
}

fn parse_lrc_line(raw_line: &str, parsed: &mut ParsedLrc, budget: &mut ExpansionBudget) -> bool {
    let mut rest = raw_line.trim_start();
    let mut starts: Vec<i64> = Vec::new();
    while let Some(after_open) = rest.strip_prefix('[') {
        let Some(close) = after_open.find(']') else { break };
        let tag = &after_open[..close];
        if let Some(start) = parse_timestamp(tag) {
            starts.push(start);
        } else {
            apply_metadata_tag(tag, parsed);
        }
        rest = after_open[close + 1..].trim_start();
    }
    if starts.is_empty() {
        return true;
    }
    let value = rest.trim().to_string();
    for start_ms in starts {
        if budget.lines >= EXPANDED_LINE_CAP
            || budget.bytes.checked_add(value.len()).is_none_or(|total| total > EXPANDED_BYTE_BUDGET)
        {
            return false;
        }
        budget.bytes += value.len();
        budget.lines += 1;
        parsed.lines.push(LrcLine { start_ms, value: value.clone() });
    }
    true
}

fn apply_metadata_tag(tag: &str, parsed: &mut ParsedLrc) {
    let Some((key, value)) = tag.split_once(':') else { return };
    let value = value.trim();
    match key.trim().to_ascii_lowercase().as_str() {
        "ar" if !value.is_empty() => parsed.artist = Some(value.to_string()),
        "ti" if !value.is_empty() => parsed.title = Some(value.to_string()),
        "offset" => {
            if let Ok(offset) = value.parse::<i64>() {
                parsed.offset_ms = offset;
            }
        }
        _ => {}
    }
}

/// Parses one `[mm:ss.xx]` tag body into milliseconds.
fn parse_timestamp(tag: &str) -> Option<i64> {
    let (minutes, seconds) = tag.trim().split_once(':')?;
    let minutes: i64 = minutes.trim().parse().ok()?;
    let (secs, frac) = match seconds.trim().split_once('.') {
        Some((secs, frac)) => (secs, frac),
        None => (seconds.trim(), ""),
    };
    let secs: i64 = secs.trim().parse().ok()?;
    if minutes < 0 || secs < 0 {
        return None;
    }
    let millis = parse_fraction_millis(frac.trim())?;
    minutes
        .checked_mul(60)
        .and_then(|total| total.checked_add(secs))
        .and_then(|total| total.checked_mul(1000))
        .and_then(|total| total.checked_add(millis))
}

fn parse_fraction_millis(frac: &str) -> Option<i64> {
    if frac.is_empty() {
        return Some(0);
    }
    if !frac.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    let scaled = match frac.len() {
        1 => format!("{frac}00"),
        2 => format!("{frac}0"),
        _ => frac[..3].to_string(),
    };
    scaled.parse().ok()
}

/// Case- and accent-insensitive comparison key of one text.
fn normalize(text: &str) -> String {
    deunicode_string(text).to_lowercase().split_whitespace().collect::<Vec<_>>().join(" ")
}

fn primary_artist(index: &MusicIndex, track: &MusicTrack) -> Option<String> {
    track.artist_ids.first().and_then(|id| index.artists().get(*id)).map(|artist| artist.name.to_string())
}

fn artist_matches(index: &MusicIndex, track: &MusicTrack, wanted_normalized: &str) -> bool {
    track
        .artist_ids
        .iter()
        .filter_map(|id| index.artists().get(*id))
        .any(|artist| normalize(&artist.name) == wanted_normalized)
}

/// Reads at most the cap from one opened file as lossy UTF-8.
async fn read_capped(file: &tokio::fs::File) -> Option<String> {
    let file = file.try_clone().await.ok()?;
    let mut bytes = Vec::new();
    file.take(LYRICS_READ_CAP).read_to_end(&mut bytes).await.ok()?;
    Some(String::from_utf8_lossy(&bytes).into_owned())
}

/// Sidecar lyrics of one track. The path comes from the index, so
/// it passes the same scan root check as a stream file and reads
/// through the checked handle; a sidecar outside the roots reads
/// as no lyrics.
pub(crate) async fn sidecar_lrc(state: &Arc<AppState>, tags: &MusicTrackTags) -> Option<ParsedLrc> {
    let path = tags.lyrics_path.as_ref()?;
    let checked = checked_track_file(state, path.as_ref()).await?;
    let text = read_capped(&checked.file).await?;
    let parsed = parse_lrc(&text);
    (!parsed.lines.is_empty()).then_some(parsed)
}

/// Embedded lyrics of one track, read from its catalog entry. An
/// entry that is gone or belongs to another file by now reads as no
/// lyrics.
pub(crate) async fn embedded_lyrics(
    state: &Arc<AppState>,
    track: &MusicTrack,
    tags: &MusicTrackTags,
) -> Option<String> {
    let entry = storage_for(state).load_by_uuid(tags.lyrics_entry.as_deref()?).await?;
    if entry.file_path != *track.path {
        return None;
    }
    let MediaMetadata::Music(metadata) = entry.metadata else { return None };
    metadata.lyrics.map(|text| text.trim().to_string()).filter(|text| !text.is_empty())
}

/// Plain lyrics text of one track: embedded text first, else the
/// sidecar lines without timestamps, repeats collapsed.
async fn plain_lyrics(state: &Arc<AppState>, track: &MusicTrack, tags: &MusicTrackTags) -> Option<String> {
    if let Some(embedded) = embedded_lyrics(state, track, tags).await {
        return Some(embedded);
    }
    let parsed = sidecar_lrc(state, tags).await?;
    let mut values: Vec<&str> = Vec::new();
    for line in &parsed.lines {
        if values.last() != Some(&line.value.as_str()) {
            values.push(&line.value);
        }
    }
    let joined = values.join("\n");
    (!joined.trim().is_empty()).then_some(joined)
}

#[derive(Serialize)]
struct LyricsPayload {
    lyrics: LyricsBody,
}

#[derive(Serialize, Default)]
struct LyricsBody {
    #[serde(skip_serializing_if = "Option::is_none")]
    artist: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    title: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    value: Option<String>,
}

pub async fn get_lyrics(req: SubsonicRequest) -> SubsonicResult<Value> {
    let artist = req.params.get("artist").unwrap_or_default();
    let title = req.params.get("title").unwrap_or_default();
    let mut body = LyricsBody::default();
    if !artist.trim().is_empty() || !title.trim().is_empty() {
        if let Some(track) = find_track(&req.view, artist, title) {
            if let Some(value) = plain_lyrics(&req.state, track, &req.index.track_tags(track)).await {
                body = LyricsBody {
                    artist: primary_artist(&req.index, track),
                    title: Some(track.title.to_string()),
                    value: Some(value),
                };
            }
        }
    }
    serde_json::to_value(LyricsPayload { lyrics: body }).map_err(SubsonicError::from)
}

fn find_track<'a>(view: &'a MusicView, artist: &str, title: &str) -> Option<&'a MusicTrack> {
    let index = view.index();
    let wanted_title = (!title.trim().is_empty()).then(|| normalize(title));
    let wanted_artist = (!artist.trim().is_empty()).then(|| normalize(artist));
    view.visible_track_indices().iter().filter_map(|position| index.tracks().get(*position)).find(|track| {
        let title_ok = wanted_title.as_ref().is_none_or(|wanted| normalize(&track.title) == *wanted);
        title_ok && wanted_artist.as_ref().is_none_or(|wanted| artist_matches(index, track, wanted))
    })
}

#[derive(Serialize)]
struct LyricsListPayload {
    #[serde(rename = "lyricsList")]
    lyrics_list: LyricsListBody,
}

#[derive(Serialize)]
struct LyricsListBody {
    #[serde(rename = "structuredLyrics")]
    structured_lyrics: Vec<StructuredLyrics>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct StructuredLyrics {
    display_artist: String,
    display_title: String,
    lang: String,
    offset: i64,
    synced: bool,
    line: Vec<LyricsLine>,
}

#[derive(Serialize)]
struct LyricsLine {
    #[serde(skip_serializing_if = "Option::is_none")]
    start: Option<i64>,
    value: String,
}

pub async fn get_lyrics_by_song_id(req: SubsonicRequest) -> SubsonicResult<Value> {
    let id = req.params.get("id").ok_or_else(|| SubsonicError::missing_parameter("id"))?;
    let track = req.require_visible_track(id)?.clone();
    let tags = req.index.track_tags(&track);
    let mut entries: Vec<StructuredLyrics> = Vec::new();
    if let Some(parsed) = sidecar_lrc(&req.state, &tags).await {
        entries.push(StructuredLyrics {
            display_artist: parsed.artist.clone().or_else(|| primary_artist(&req.index, &track)).unwrap_or_default(),
            display_title: parsed.title.clone().unwrap_or_else(|| track.title.to_string()),
            lang: UNKNOWN_LANG.to_string(),
            offset: parsed.offset_ms,
            synced: true,
            line: parsed
                .lines
                .iter()
                .map(|line| LyricsLine { start: Some(line.start_ms), value: line.value.clone() })
                .collect(),
        });
    }
    if let Some(embedded) = embedded_lyrics(&req.state, &track, &tags).await {
        entries.push(StructuredLyrics {
            display_artist: primary_artist(&req.index, &track).unwrap_or_default(),
            display_title: track.title.to_string(),
            lang: UNKNOWN_LANG.to_string(),
            offset: 0,
            synced: false,
            line: embedded.lines().map(|line| LyricsLine { start: None, value: line.to_string() }).collect(),
        });
    }
    let payload = LyricsListPayload { lyrics_list: LyricsListBody { structured_lyrics: entries } };
    serde_json::to_value(payload).map_err(SubsonicError::from)
}

/// Writes the catalog entries of a test index to the storage of `state`.
#[cfg(test)]
pub(crate) fn store_test_entries(state: &Arc<AppState>, entries: &[tuliprox_library::library::MetadataCacheEntry]) {
    let config = state.app_config.config.load();
    let library =
        tuliprox_library::library::resolve_metadata_storage_path(config.metadata_update.as_ref(), &config.storage_dir)
            .join("library");
    std::fs::create_dir_all(&library).expect("catalog dir");
    for entry in entries {
        let json = serde_json::to_vec(entry).expect("catalog entry json");
        std::fs::write(library.join(format!("{}.json", entry.uuid)), json).expect("catalog entry write");
    }
}

#[cfg(test)]
mod tests {
    use super::{parse_lrc, LrcLine};

    fn starts(parsed: &super::ParsedLrc) -> Vec<(i64, &str)> {
        parsed.lines.iter().map(|line| (line.start_ms, line.value.as_str())).collect()
    }

    #[test]
    fn timestamps_offset_and_meta_tags_parse() {
        let parsed = parse_lrc(
            "[ar:The Artist]\n[ti:The Title]\n[offset:-250]\n[00:01.00]first\n[00:02.50]second\n[01:03]third\n",
        );
        assert_eq!(parsed.artist.as_deref(), Some("The Artist"));
        assert_eq!(parsed.title.as_deref(), Some("The Title"));
        assert_eq!(parsed.offset_ms, -250);
        assert_eq!(starts(&parsed), vec![(1000, "first"), (2500, "second"), (63000, "third")]);
    }

    #[test]
    fn positive_offset_and_fraction_widths() {
        let parsed = parse_lrc("[offset:+120]\n[00:00.5]a\n[00:00.05]b\n[00:00.005]c\n[00:00.1234]d\n");
        assert_eq!(parsed.offset_ms, 120);
        assert_eq!(starts(&parsed), vec![(5, "c"), (50, "b"), (123, "d"), (500, "a")]);
    }

    #[test]
    fn multiple_timestamps_share_one_text_and_sort_by_start() {
        let parsed = parse_lrc("[00:10.00][00:05.00]chorus\n[00:07.00]verse\n");
        assert_eq!(starts(&parsed), vec![(5000, "chorus"), (7000, "verse"), (10000, "chorus")]);
    }

    #[test]
    fn other_tags_and_malformed_lines_are_ignored() {
        let parsed = parse_lrc(
            "[by:Someone]\n[al:Album]\nplain text line\n[00:xx.00]bad time\n[not closed\n[00:04.00]kept\n[]empty tag\n[zz]no time\n",
        );
        assert_eq!(parsed.artist, None);
        assert_eq!(parsed.title, None);
        assert_eq!(parsed.offset_ms, 0);
        assert_eq!(starts(&parsed), vec![(4000, "kept")]);
    }

    #[test]
    fn huge_timestamp_minutes_are_dropped_without_overflow() {
        let parsed = parse_lrc("[9223372036854775807:00]huge\n[00:01.00]kept\n");
        assert_eq!(starts(&parsed), vec![(1000, "kept")]);
    }

    #[test]
    fn find_track_matches_the_wanted_artist_once_before_the_loop() {
        use tuliprox_library::library::{
            music_index::{MusicIndex, MusicScanDir},
            MediaMetadata, MetadataCacheEntry, MusicMetadata,
        };
        let entry = |path: &str, artist: &str| {
            MetadataCacheEntry::new(
                path.to_string(),
                1,
                1,
                MediaMetadata::Music(MusicMetadata {
                    title: "Same Song".to_string(),
                    artist: artist.to_string(),
                    album: "Album".to_string(),
                    album_artist: Some(artist.to_string()),
                    ..MusicMetadata::default()
                }),
            )
        };
        let entries = vec![entry("/lib/a/01.mp3", "First Artist"), entry("/lib/b/01.mp3", "Second Artist")];
        let index = MusicIndex::build(
            &entries,
            &[MusicScanDir {
                path: "/lib".to_string(),
                name: String::new(),
                content_type: shared::model::LibraryContentType::Music,
                recursive: true,
                name_pattern: String::new(),
            }],
            "The",
        );
        let all_ids: Vec<String> = index.tracks().iter().map(|track| track.id.to_string()).collect();
        let view = crate::api::model::MusicView::build(
            std::sync::Arc::new(index),
            std::sync::Arc::new(crate::api::model::TargetMusicSet::new(all_ids)),
        );
        let found = super::find_track(&view, "Second Artist", "Same Song").expect("track found");
        assert_eq!(found.path.as_ref(), "/lib/b/01.mp3");
        assert!(super::find_track(&view, "Missing Artist", "Same Song").is_none());
        assert!(super::find_track(&view, "Second Artist", "Other Song").is_none());
        assert!(super::find_track(&view, "", "Same Song").is_some());
    }

    #[test]
    fn empty_text_parses_to_nothing() {
        let parsed = parse_lrc("");
        assert_eq!(parsed.lines, Vec::<LrcLine>::new());
        assert_eq!(parsed.offset_ms, 0);
    }

    #[test]
    fn bom_before_first_tag_is_stripped_once() {
        let parsed = parse_lrc("\u{FEFF}[00:01.00]first\n[00:02.00]second\n");
        assert_eq!(starts(&parsed), vec![(1000, "first"), (2000, "second")]);
    }

    #[test]
    fn expansion_stops_at_the_line_cap() {
        let mut text = "[00:01.00]".repeat(20_000);
        text.push_str("chorus\n");
        let parsed = parse_lrc(&text);
        assert_eq!(parsed.lines.len(), 10_000);
        assert!(parsed.lines.iter().all(|line| line.start_ms == 1000 && line.value == "chorus"));
    }

    #[test]
    fn expansion_stops_at_the_byte_budget() {
        let value = "x".repeat(1000);
        let mut text = "[00:01.00]".repeat(3000);
        text.push_str(&value);
        text.push('\n');
        let parsed = parse_lrc(&text);
        assert_eq!(parsed.lines.len(), (2 * 1024 * 1024) / 1000);
        let total: usize = parsed.lines.iter().map(|line| line.value.len()).sum();
        assert_eq!(total, parsed.lines.len() * 1000);
        assert!(total <= 2 * 1024 * 1024);
    }
}
