//! Pure music helpers: ffprobe tag parsing and folder or file name
//! derivation. Neither function touches the network or the file system.

use crate::library::metadata::ReplayGain;
use serde_json::Value;
use std::path::{Path, PathBuf};

pub const UNKNOWN_ARTIST: &str = "Unknown Artist";
pub const UNKNOWN_ALBUM: &str = "Unknown Album";

/// Folder image names in priority order. Matching ignores case.
pub const COVER_IMAGE_NAMES: [&str; 6] =
    ["cover.jpg", "cover.png", "folder.jpg", "folder.png", "front.jpg", "front.png"];

/// Cap for embedded lyrics, in bytes. Longer text is cut on a char
/// boundary at or below this size.
pub const MAX_LYRICS_BYTES: usize = 64 * 1024;

/// Text tags read from `format.tags`, then the audio stream `tags`.
/// Every `Option` field is `None` when the tag is missing, blank, or
/// does not parse. `artist`, `album_artist`, and `genre` hold the first
/// value of the matching multi-valued list.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct MusicTags {
    pub title: Option<String>,
    pub artist: Option<String>,
    pub album_artist: Option<String>,
    pub album: Option<String>,
    pub track: Option<u32>,
    pub disc: Option<u32>,
    pub year: Option<u32>,
    pub genre: Option<String>,
    pub artists: Vec<String>,
    pub album_artists: Vec<String>,
    pub genres: Vec<String>,
    pub compilation: bool,
    pub title_sort: Option<String>,
    pub artist_sort: Option<String>,
    pub album_sort: Option<String>,
    pub album_artist_sort: Option<String>,
    pub mb_track_id: Option<String>,
    pub mb_recording_id: Option<String>,
    pub mb_album_id: Option<String>,
    pub mb_artist_id: Option<String>,
    pub mb_album_artist_id: Option<String>,
    pub mb_release_group_id: Option<String>,
    pub replay_gain: Option<ReplayGain>,
    pub disc_subtitle: Option<String>,
    pub bpm: Option<u32>,
    pub isrc: Vec<String>,
    pub comment: Option<String>,
    pub lyrics: Option<String>,
}

impl MusicTags {
    /// True when at least one tag carried a usable value.
    #[must_use]
    pub fn has_any_tag(&self) -> bool {
        self.title.is_some()
            || self.artist.is_some()
            || self.album_artist.is_some()
            || self.album.is_some()
            || self.track.is_some()
            || self.disc.is_some()
            || self.year.is_some()
            || !self.artists.is_empty()
            || !self.album_artists.is_empty()
            || !self.genres.is_empty()
            || self.compilation
            || self.title_sort.is_some()
            || self.artist_sort.is_some()
            || self.album_sort.is_some()
            || self.album_artist_sort.is_some()
            || self.mb_track_id.is_some()
            || self.mb_recording_id.is_some()
            || self.mb_album_id.is_some()
            || self.mb_artist_id.is_some()
            || self.mb_album_artist_id.is_some()
            || self.mb_release_group_id.is_some()
            || self.replay_gain.is_some()
            || self.disc_subtitle.is_some()
            || self.bpm.is_some()
            || !self.isrc.is_empty()
            || self.comment.is_some()
            || self.lyrics.is_some()
    }
}

/// Technical values read from one ffprobe document.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ParsedMusicProbe {
    pub tags: MusicTags,
    pub duration_secs: Option<u32>,
    pub bit_rate_kbps: Option<u32>,
    pub sample_rate: Option<u32>,
    pub bit_depth: Option<u32>,
    pub channels: Option<u32>,
    pub size_bytes: Option<u64>,
    pub has_cover_art: bool,
}

/// Names derived from folder and file names when tags are missing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DerivedMusicNames {
    pub artist: String,
    pub album: String,
    pub title: String,
    pub track: Option<u32>,
    pub disc: Option<u32>,
    pub year: Option<u32>,
}

/// Parses a track or disc tag such as `3`, `03`, or `3/12`. Zero and
/// non-numeric input return `None`.
pub fn parse_track_number(raw: &str) -> Option<u32> {
    let head = raw.trim().split('/').next()?.trim();
    let parsed = head.parse::<u32>().ok()?;
    (parsed > 0).then_some(parsed)
}

/// Parses a year tag such as `2001` or a date such as `2001-05-03`.
pub fn parse_year(raw: &str) -> Option<u32> {
    let trimmed = raw.trim();
    let digits: String = trimmed.chars().take_while(char::is_ascii_digit).collect();
    if digits.len() != 4 {
        return None;
    }
    let year = digits.parse::<u32>().ok()?;
    (1000..=9999).contains(&year).then_some(year)
}

fn parse_exact_year(raw: &str) -> Option<u32> {
    let trimmed = raw.trim();
    if trimmed.len() != 4 || !trimmed.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let year = trimmed.parse::<u32>().ok()?;
    (1000..=9999).contains(&year).then_some(year)
}

/// Parses a disc folder name such as `CD1`, `CD 2`, or `Disc 3`.
pub fn parse_disc_folder(name: &str) -> Option<u32> {
    let lowered = name.trim().to_ascii_lowercase();
    let rest =
        lowered.strip_prefix("disc").or_else(|| lowered.strip_prefix("disk")).or_else(|| lowered.strip_prefix("cd"))?;
    let digits = rest.trim();
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let number = digits.parse::<u32>().ok()?;
    (number > 0).then_some(number)
}

/// Splits a trailing `(2001)` or `[2001]` year, or a leading `2001 -`
/// year, from an album folder name.
pub fn split_album_year(name: &str) -> (String, Option<u32>) {
    let trimmed = name.trim();
    if let (Some(head), Some(rest)) = (trimmed.get(..4), trimmed.get(4..)) {
        if let Some(year) = parse_exact_year(head) {
            if let Some(album) = rest.trim_start().strip_prefix('-') {
                let album = album.trim();
                if !album.is_empty() {
                    return (album.to_string(), Some(year));
                }
            }
        }
    }
    for (open, close) in [('(', ')'), ('[', ']')] {
        if trimmed.ends_with(close) {
            if let Some(start) = trimmed.rfind(open) {
                let inside = &trimmed[start + 1..trimmed.len() - 1];
                if let Some(year) = parse_exact_year(inside) {
                    let album = trimmed[..start].trim();
                    return (album.to_string(), Some(year));
                }
            }
        }
    }
    (trimmed.to_string(), None)
}

// One tag source as (lowercased key, trimmed text) pairs in probe order.
// Keeping the pairs handles duplicate keys that differ only in case.
type TagPairs = Vec<(String, String)>;

fn tag_pairs(tags: Option<&serde_json::Map<String, Value>>) -> TagPairs {
    tags.map_or_else(Vec::new, |map| {
        map.iter()
            .map(|(key, value)| {
                let text = match value {
                    Value::String(text) => text.trim().to_string(),
                    Value::Number(number) => number.to_string(),
                    Value::Bool(flag) => flag.to_string(),
                    _ => String::new(),
                };
                (key.to_ascii_lowercase(), text)
            })
            .collect()
    })
}

fn tag_text(pairs: &TagPairs, keys: &[&str]) -> Option<String> {
    for key in keys {
        for (name, text) in pairs {
            if name == key && !text.is_empty() {
                return Some(text.clone());
            }
        }
    }
    None
}

fn lookup_tag(format_tags: &TagPairs, stream_tags: &TagPairs, keys: &[&str]) -> Option<String> {
    tag_text(format_tags, keys).or_else(|| tag_text(stream_tags, keys))
}

/// First candidate in precedence order that parses. A present but
/// unparsable format tag does not hide a parsable stream tag.
fn lookup_parsed<T>(
    format_tags: &TagPairs,
    stream_tags: &TagPairs,
    keys: &[&str],
    parse: fn(&str) -> Option<T>,
) -> Option<T> {
    for source in [format_tags, stream_tags] {
        for key in keys {
            for (name, text) in source {
                if name == key {
                    if let Some(value) = parse(text) {
                        return Some(value);
                    }
                }
            }
        }
    }
    None
}

fn prefixed_tag(pairs: &TagPairs, prefix: &str) -> Option<String> {
    pairs.iter().find(|(name, text)| name.starts_with(prefix) && !text.is_empty()).map(|(_, text)| text.clone())
}

// Splits a multi-valued tag on ";" and NUL, the separators ffprobe uses
// for repeated values. Entries are trimmed, blanks dropped, and exact
// duplicates removed keeping the first occurrence.
fn split_multi(raw: &str) -> Vec<String> {
    let mut values: Vec<String> = Vec::new();
    for part in raw.split([';', '\0']) {
        let value = part.trim();
        if !value.is_empty() && !values.iter().any(|seen| seen == value) {
            values.push(value.to_string());
        }
    }
    values
}

fn is_true_tag(raw: &str) -> bool {
    let lowered = raw.trim().to_ascii_lowercase();
    lowered == "1" || lowered == "true"
}

// Parses a gain or peak such as "-6.50 dB", "+1.2 dB", or "0.976562".
// A trailing "dB" unit is optional and matching ignores case.
fn parse_gain_db(raw: &str) -> Option<f32> {
    let trimmed = raw.trim();
    let bytes = trimmed.as_bytes();
    let has_db_suffix = bytes.len() >= 2
        && bytes[bytes.len() - 2].eq_ignore_ascii_case(&b'd')
        && bytes[bytes.len() - 1].eq_ignore_ascii_case(&b'b');
    let number = if has_db_suffix { trimmed[..trimmed.len() - 2].trim() } else { trimmed };
    let parsed = number.parse::<f32>().ok()?;
    parsed.is_finite().then_some(parsed)
}

// Parses an R128 gain: a signed integer in Q7.8 fixed point, where the
// decibel value is value / 256 + 5.
fn parse_r128_gain(raw: &str) -> Option<f32> {
    let value = raw.trim().parse::<i64>().ok()?;
    #[allow(clippy::cast_precision_loss)]
    let db = value as f64 / 256.0 + 5.0;
    if !db.is_finite() {
        return None;
    }
    #[allow(clippy::cast_possible_truncation)]
    Some(db as f32)
}

fn parse_bpm(raw: &str) -> Option<u32> {
    let parsed = raw.trim().parse::<u32>().ok()?;
    (parsed > 0).then_some(parsed)
}

fn cap_lyrics(raw: &str) -> String {
    if raw.len() <= MAX_LYRICS_BYTES {
        return raw.to_string();
    }
    let mut end = MAX_LYRICS_BYTES;
    while !raw.is_char_boundary(end) {
        end -= 1;
    }
    raw[..end].to_string()
}

fn value_as_u64(value: Option<&Value>) -> Option<u64> {
    match value {
        Some(Value::Number(number)) => number.as_u64(),
        Some(Value::String(text)) => text.trim().parse::<u64>().ok(),
        _ => None,
    }
}

fn value_as_u32(value: Option<&Value>) -> Option<u32> {
    value_as_u64(value).and_then(|parsed| u32::try_from(parsed).ok()).filter(|parsed| *parsed > 0)
}

fn value_as_f64(value: Option<&Value>) -> Option<f64> {
    match value {
        Some(Value::Number(number)) => number.as_f64(),
        Some(Value::String(text)) => text.trim().parse::<f64>().ok(),
        _ => None,
    }
}

fn duration_secs(value: Option<&Value>) -> Option<u32> {
    let seconds = value_as_f64(value)?;
    if !seconds.is_finite() || seconds <= 0.0 {
        return None;
    }
    let rounded = seconds.round();
    if !(1.0..=f64::from(u32::MAX)).contains(&rounded) {
        return None;
    }
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    Some(rounded as u32)
}

fn bit_rate_kbps(value: Option<&Value>) -> Option<u32> {
    let bps = value_as_u64(value)?;
    let kbps = bps.saturating_add(500) / 1000;
    u32::try_from(kbps).ok().filter(|parsed| *parsed > 0)
}

fn is_audio_stream(stream: &Value) -> bool {
    match stream.get("codec_type").and_then(Value::as_str) {
        Some(codec_type) => codec_type == "audio",
        None => stream.get("channels").is_some(),
    }
}

/// Parses one ffprobe JSON document (`-show_streams -show_format`) into
/// music tags and technical values. Tag keys match case-insensitively and
/// blank values count as missing. `format.tags` wins over the audio
/// stream `tags`, which some containers carry on the stream instead.
///
/// The single-valued `artist` and `album_artist` tags are never split.
/// When no album artist tag exists, `album_artist` falls back to
/// `artist`. `MusicBrainz` ids follow the container frames: in Vorbis,
/// `MUSICBRAINZ_TRACKID` is the recording id and
/// `MUSICBRAINZ_RELEASETRACKID` is the release track id; in ID3 and MP4,
/// `MusicBrainz Track Id` is the recording id and
/// `MusicBrainz Release Track Id` is the release track id.
pub fn parse_music_probe(json: &Value) -> ParsedMusicProbe {
    let format = json.get("format");
    let streams = json.get("streams").and_then(Value::as_array);
    let audio_stream = streams.and_then(|list| list.iter().find(|stream| is_audio_stream(stream)));

    let format_tags = tag_pairs(format.and_then(|value| value.get("tags")).and_then(Value::as_object));
    let stream_tags = tag_pairs(audio_stream.and_then(|stream| stream.get("tags")).and_then(Value::as_object));
    let get = |keys: &[&str]| lookup_tag(&format_tags, &stream_tags, keys);

    let mut tags = MusicTags::default();
    tags.title = get(&["title"]);
    tags.artist = get(&["artist"]);
    tags.album_artist = get(&["album_artist", "albumartist"]).or_else(|| tags.artist.clone());
    tags.album = get(&["album"]);
    tags.track = lookup_parsed(&format_tags, &stream_tags, &["track"], parse_track_number);
    tags.disc = lookup_parsed(&format_tags, &stream_tags, &["disc", "discnumber", "disk"], parse_track_number);
    tags.year = lookup_parsed(&format_tags, &stream_tags, &["date", "year"], parse_year);
    tags.artists = get(&["artists"]).map_or_else(Vec::new, |raw| split_multi(&raw));
    if tags.artists.is_empty() {
        tags.artists = tags.artist.clone().into_iter().collect();
    }
    tags.album_artists = get(&["albumartists", "album_artists"]).map_or_else(Vec::new, |raw| split_multi(&raw));
    if tags.album_artists.is_empty() {
        tags.album_artists = tags.album_artist.clone().into_iter().collect();
    }
    tags.genres = get(&["genre"]).map_or_else(Vec::new, |raw| split_multi(&raw));
    tags.genre = tags.genres.first().cloned();
    let flagged = get(&["compilation", "tcmp", "cpil"]).is_some_and(|raw| is_true_tag(&raw));
    let various = tags.album_artist.as_deref().is_some_and(|name| name.trim().eq_ignore_ascii_case("Various Artists"));
    tags.compilation = flagged || various;
    tags.title_sort = get(&["titlesort", "tsot"]);
    tags.artist_sort = get(&["artistsort", "tsop"]);
    tags.album_sort = get(&["albumsort", "tsoa"]);
    tags.album_artist_sort = get(&["albumartistsort", "album_artist_sort", "tso2"]);
    tags.mb_track_id =
        get(&["musicbrainz_releasetrackid", "musicbrainz release track id", "musicbrainzreleasetrackid"]);
    tags.mb_recording_id =
        get(&["musicbrainz track id", "musicbrainz_recordingid", "musicbrainz_trackid", "musicbrainztrackid"]);
    tags.mb_album_id = get(&["musicbrainz_albumid", "musicbrainz album id", "musicbrainzalbumid"]);
    tags.mb_artist_id = get(&["musicbrainz_artistid", "musicbrainz artist id", "musicbrainzartistid"]);
    tags.mb_album_artist_id =
        get(&["musicbrainz_albumartistid", "musicbrainz album artist id", "musicbrainzalbumartistid"]);
    tags.mb_release_group_id =
        get(&["musicbrainz_releasegroupid", "musicbrainz release group id", "musicbrainzreleasegroupid"]);
    let track_gain = lookup_parsed(&format_tags, &stream_tags, &["replaygain_track_gain"], parse_gain_db)
        .or_else(|| lookup_parsed(&format_tags, &stream_tags, &["r128_track_gain"], parse_r128_gain));
    let album_gain = lookup_parsed(&format_tags, &stream_tags, &["replaygain_album_gain"], parse_gain_db)
        .or_else(|| lookup_parsed(&format_tags, &stream_tags, &["r128_album_gain"], parse_r128_gain));
    let track_peak = lookup_parsed(&format_tags, &stream_tags, &["replaygain_track_peak"], parse_gain_db);
    let album_peak = lookup_parsed(&format_tags, &stream_tags, &["replaygain_album_peak"], parse_gain_db);
    if track_gain.is_some() || track_peak.is_some() || album_gain.is_some() || album_peak.is_some() {
        tags.replay_gain = Some(ReplayGain { track_gain, track_peak, album_gain, album_peak });
    }
    tags.disc_subtitle = get(&["discsubtitle", "tsst", "setsubtitle"]);
    tags.bpm = lookup_parsed(&format_tags, &stream_tags, &["bpm", "tbpm"], parse_bpm);
    tags.isrc = get(&["isrc", "tsrc"]).map_or_else(Vec::new, |raw| split_multi(&raw));
    tags.comment = get(&["comment"]);
    tags.lyrics = tag_text(&format_tags, &["lyrics", "unsyncedlyrics", "uslt"])
        .or_else(|| prefixed_tag(&format_tags, "lyrics-"))
        .or_else(|| prefixed_tag(&format_tags, "unsyncedlyrics-"))
        .or_else(|| tag_text(&stream_tags, &["lyrics", "unsyncedlyrics", "uslt"]))
        .or_else(|| prefixed_tag(&stream_tags, "lyrics-"))
        .or_else(|| prefixed_tag(&stream_tags, "unsyncedlyrics-"))
        .map(|raw| cap_lyrics(&raw));
    let has_cover_art = streams.is_some_and(|list| {
        list.iter().any(|stream| {
            stream.get("disposition").and_then(|value| value.get("attached_pic")).and_then(Value::as_u64) == Some(1)
        })
    });

    ParsedMusicProbe {
        tags,
        duration_secs: duration_secs(format.and_then(|value| value.get("duration")))
            .or_else(|| duration_secs(audio_stream.and_then(|stream| stream.get("duration")))),
        bit_rate_kbps: bit_rate_kbps(format.and_then(|value| value.get("bit_rate")))
            .or_else(|| bit_rate_kbps(audio_stream.and_then(|stream| stream.get("bit_rate")))),
        sample_rate: value_as_u32(audio_stream.and_then(|stream| stream.get("sample_rate"))),
        bit_depth: value_as_u32(audio_stream.and_then(|stream| stream.get("bits_per_raw_sample")))
            .or_else(|| value_as_u32(audio_stream.and_then(|stream| stream.get("bits_per_sample")))),
        channels: value_as_u32(audio_stream.and_then(|stream| stream.get("channels"))),
        size_bytes: value_as_u64(format.and_then(|value| value.get("size"))),
        has_cover_art,
    }
}

fn split_leading_track(stem: &str) -> (Option<u32>, String) {
    let trimmed = stem.trim();
    let digit_count = trimmed.bytes().take_while(u8::is_ascii_digit).count();
    if (1..=3).contains(&digit_count) {
        if let Some(rest) = trimmed[digit_count..].trim_start().strip_prefix('-') {
            let remainder = rest.trim();
            if !remainder.is_empty() {
                return (parse_track_number(&trimmed[..digit_count]), remainder.to_string());
            }
        }
    }
    (None, trimmed.to_string())
}

fn split_artist_title(rest: &str) -> (Option<String>, String) {
    if let Some(index) = rest.find(" - ") {
        let artist = rest[..index].trim();
        let title = rest[index + 3..].trim();
        if !artist.is_empty() && !title.is_empty() {
            return (Some(artist.to_string()), title.to_string());
        }
    }
    (None, rest.trim().to_string())
}

/// Derives names from folder components relative to the scan root and a
/// file name. A single folder counts as the album folder. Disc folders
/// move the album to the parent folder.
pub fn derive_music_names_from_components(folders: &[String], file_name: &str) -> DerivedMusicNames {
    let stem = Path::new(file_name).file_stem().and_then(|value| value.to_str()).unwrap_or(file_name);
    let (track, after_track) = split_leading_track(stem);
    let (artist_from_name, title_from_name) = split_artist_title(&after_track);

    let mut disc = None;
    let mut artist_folder: Option<String> = None;
    let mut album_folder: Option<String> = None;
    if let Some(last) = folders.last() {
        if let Some(disc_number) = parse_disc_folder(last) {
            disc = Some(disc_number);
            album_folder = folders.len().checked_sub(2).and_then(|index| folders.get(index)).cloned();
            artist_folder = folders.len().checked_sub(3).and_then(|index| folders.get(index)).cloned();
        } else {
            album_folder = Some(last.clone());
            if folders.len() >= 2 {
                artist_folder = folders.get(folders.len() - 2).cloned();
            }
        }
    }

    let (album, year) = match &album_folder {
        Some(raw) => split_album_year(raw),
        None => (String::new(), None),
    };
    let artist = artist_from_name
        .filter(|value| !value.trim().is_empty())
        .or_else(|| artist_folder.filter(|value| !value.trim().is_empty()))
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| UNKNOWN_ARTIST.to_string());

    DerivedMusicNames {
        artist,
        album: if album.is_empty() { UNKNOWN_ALBUM.to_string() } else { album },
        title: if title_from_name.is_empty() { stem.trim().to_string() } else { title_from_name },
        track,
        disc,
        year,
    }
}

/// Returns the album folder for a track. A disc folder below the scan
/// root resolves to its parent folder. `relative_folders` holds the
/// folder names below the scan root (empty directly in it), so a
/// disc-named scan root itself never resolves upward.
pub fn album_directory(file_path: &Path, relative_folders: &[String]) -> PathBuf {
    let parent = file_path.parent().unwrap_or(file_path);
    let is_disc = !relative_folders.is_empty()
        && parent.file_name().and_then(|name| name.to_str()).is_some_and(|name| parse_disc_folder(name).is_some());
    if is_disc {
        return parent.parent().map_or_else(|| parent.to_path_buf(), Path::to_path_buf);
    }
    parent.to_path_buf()
}

/// Finds the sidecar `.lrc` file for a track file name: same stem in
/// the same folder. The stem match is exact; only the extension
/// ignores case.
pub fn find_lyrics_file_name(names: &[String], file_name: &str) -> Option<String> {
    let stem = Path::new(file_name).file_stem().and_then(|value| value.to_str())?;
    if stem.is_empty() {
        return None;
    }
    names
        .iter()
        .find(|name| {
            let candidate = Path::new(name.as_str());
            candidate.file_stem().and_then(|value| value.to_str()) == Some(stem)
                && candidate
                    .extension()
                    .and_then(|value| value.to_str())
                    .is_some_and(|ext| ext.eq_ignore_ascii_case("lrc"))
        })
        .cloned()
}

/// Finds a folder cover image by name. Matching ignores case and
/// `cover` wins over `folder`, which wins over `front`.
pub fn find_cover_image_name(names: &[String]) -> Option<String> {
    for candidate in COVER_IMAGE_NAMES {
        if let Some(found) = names.iter().find(|name| name.eq_ignore_ascii_case(candidate)) {
            return Some(found.clone());
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::{
        album_directory, derive_music_names_from_components, find_cover_image_name, find_lyrics_file_name,
        parse_disc_folder, parse_music_probe, parse_track_number, parse_year, split_album_year, ReplayGain,
        MAX_LYRICS_BYTES,
    };
    use serde_json::json;
    use std::path::{Path, PathBuf};

    fn folders(values: &[&str]) -> Vec<String> { values.iter().map(|value| (*value).to_string()).collect() }

    #[test]
    fn track_number_accepts_plain_and_slashed_values() {
        assert_eq!(parse_track_number("3"), Some(3));
        assert_eq!(parse_track_number("03"), Some(3));
        assert_eq!(parse_track_number("3/12"), Some(3));
        assert_eq!(parse_track_number(" 3 / 12 "), Some(3));
        assert_eq!(parse_track_number("0"), None);
        assert_eq!(parse_track_number("0/12"), None);
        assert_eq!(parse_track_number("abc"), None);
        assert_eq!(parse_track_number(""), None);
        assert_eq!(parse_track_number("   "), None);
    }

    #[test]
    fn year_accepts_plain_years_and_dates() {
        assert_eq!(parse_year("2001"), Some(2001));
        assert_eq!(parse_year("2001-05-03"), Some(2001));
        assert_eq!(parse_year("2001/05/03"), Some(2001));
        assert_eq!(parse_year("99"), None);
        assert_eq!(parse_year(""), None);
        assert_eq!(parse_year("unknown"), None);
    }

    #[test]
    fn disc_folder_names_parse() {
        assert_eq!(parse_disc_folder("CD1"), Some(1));
        assert_eq!(parse_disc_folder("cd 2"), Some(2));
        assert_eq!(parse_disc_folder("Disc 2"), Some(2));
        assert_eq!(parse_disc_folder("DISC12"), Some(12));
        assert_eq!(parse_disc_folder("Disk 3"), Some(3));
        assert_eq!(parse_disc_folder("CD0"), None);
        assert_eq!(parse_disc_folder("CD"), None);
        assert_eq!(parse_disc_folder("Greatest Hits"), None);
    }

    #[test]
    fn album_year_splits_from_folder_names() {
        assert_eq!(split_album_year("Album (2001)"), ("Album".to_string(), Some(2001)));
        assert_eq!(split_album_year("Album [1999]"), ("Album".to_string(), Some(1999)));
        assert_eq!(split_album_year("2001 - Album"), ("Album".to_string(), Some(2001)));
        assert_eq!(split_album_year("Album"), ("Album".to_string(), None));
        assert_eq!(split_album_year("  Spaced  "), ("Spaced".to_string(), None));
    }

    #[test]
    fn probe_parsing_reads_tags_and_technical_values() {
        let json = json!({
            "format": {
                "duration": "212.5",
                "bit_rate": "320000",
                "size": "8500000",
                "tags": {
                    "TITLE": "  Song  ",
                    "Artist": "The Artist",
                    "ALBUM_ARTIST": "The Album Artist",
                    "album": "The Album",
                    "track": "3/12",
                    "disc": "1/2",
                    "date": "2001-05-03",
                    "genre": "Rock"
                }
            },
            "streams": [
                {"codec_type": "audio", "sample_rate": "44100", "channels": 2, "bits_per_raw_sample": "16", "bit_rate": "320000"},
                {"codec_type": "video", "disposition": {"attached_pic": 1}}
            ]
        });
        let parsed = parse_music_probe(&json);
        assert_eq!(parsed.tags.title.as_deref(), Some("Song"));
        assert_eq!(parsed.tags.artist.as_deref(), Some("The Artist"));
        assert_eq!(parsed.tags.album_artist.as_deref(), Some("The Album Artist"));
        assert_eq!(parsed.tags.album.as_deref(), Some("The Album"));
        assert_eq!(parsed.tags.track, Some(3));
        assert_eq!(parsed.tags.disc, Some(1));
        assert_eq!(parsed.tags.year, Some(2001));
        assert_eq!(parsed.tags.genre.as_deref(), Some("Rock"));
        assert_eq!(parsed.duration_secs, Some(213));
        assert_eq!(parsed.bit_rate_kbps, Some(320));
        assert_eq!(parsed.sample_rate, Some(44100));
        assert_eq!(parsed.bit_depth, Some(16));
        assert_eq!(parsed.channels, Some(2));
        assert_eq!(parsed.size_bytes, Some(8_500_000));
        assert!(parsed.has_cover_art);
    }

    #[test]
    fn probe_parsing_treats_blank_and_bad_tags_as_missing() {
        let json = json!({
            "format": {
                "duration": "not-a-number",
                "tags": {"title": "   ", "artist": "", "track": "abc", "disc": "0", "date": "unknown"}
            },
            "streams": [
                {"codec_type": "audio", "sample_rate": "0", "channels": 2, "bits_per_sample": "0"}
            ]
        });
        let parsed = parse_music_probe(&json);
        assert_eq!(parsed.tags.title, None);
        assert_eq!(parsed.tags.artist, None);
        assert_eq!(parsed.tags.track, None);
        assert_eq!(parsed.tags.disc, None);
        assert_eq!(parsed.tags.year, None);
        assert_eq!(parsed.duration_secs, None);
        assert_eq!(parsed.sample_rate, None);
        assert_eq!(parsed.bit_depth, None);
        assert!(!parsed.has_cover_art);
    }

    #[test]
    fn probe_parsing_accepts_albumartist_alias_and_year_tag() {
        let json = json!({
            "format": {"tags": {"albumartist": "Alias Artist", "year": "1998"}},
            "streams": []
        });
        let parsed = parse_music_probe(&json);
        assert_eq!(parsed.tags.album_artist.as_deref(), Some("Alias Artist"));
        assert_eq!(parsed.tags.year, Some(1998));
    }

    #[test]
    fn derive_handles_artist_album_track_layout() {
        let derived = derive_music_names_from_components(&folders(&["Artist", "Album"]), "03 - Song Name.mp3");
        assert_eq!(derived.artist, "Artist");
        assert_eq!(derived.album, "Album");
        assert_eq!(derived.title, "Song Name");
        assert_eq!(derived.track, Some(3));
        assert_eq!(derived.disc, None);
        assert_eq!(derived.year, None);
    }

    #[test]
    fn derive_handles_artist_dash_title_file_name() {
        let derived = derive_music_names_from_components(&folders(&[]), "The Artist - Song Name.flac");
        assert_eq!(derived.artist, "The Artist");
        assert_eq!(derived.album, "Unknown Album");
        assert_eq!(derived.title, "Song Name");
        assert_eq!(derived.track, None);
    }

    #[test]
    fn derive_handles_track_then_artist_file_name() {
        let derived = derive_music_names_from_components(&folders(&["Album"]), "03 - The Artist - Song.ogg");
        assert_eq!(derived.artist, "The Artist");
        assert_eq!(derived.album, "Album");
        assert_eq!(derived.title, "Song");
        assert_eq!(derived.track, Some(3));
    }

    #[test]
    fn derive_without_any_info_uses_unknowns_and_file_stem() {
        let derived = derive_music_names_from_components(&folders(&[]), "Just A Song.mp3");
        assert_eq!(derived.artist, "Unknown Artist");
        assert_eq!(derived.album, "Unknown Album");
        assert_eq!(derived.title, "Just A Song");
        assert_eq!(derived.track, None);
    }

    #[test]
    fn derive_reads_year_from_album_folder() {
        let derived = derive_music_names_from_components(&folders(&["Artist", "Album (2001)"]), "01 - Song.mp3");
        assert_eq!(derived.album, "Album");
        assert_eq!(derived.year, Some(2001));

        let prefixed = derive_music_names_from_components(&folders(&["Artist", "2001 - Album"]), "01 - Song.mp3");
        assert_eq!(prefixed.album, "Album");
        assert_eq!(prefixed.year, Some(2001));
    }

    #[test]
    fn derive_reads_disc_number_and_parent_album() {
        let derived = derive_music_names_from_components(&folders(&["Artist", "Album", "CD2"]), "01 - Song.mp3");
        assert_eq!(derived.artist, "Artist");
        assert_eq!(derived.album, "Album");
        assert_eq!(derived.disc, Some(2));
        assert_eq!(derived.title, "Song");
    }

    #[test]
    fn derive_keeps_unicode_names() {
        let derived = derive_music_names_from_components(&folders(&["Björk", "Homogenic"]), "05 - Jóga.mp3");
        assert_eq!(derived.artist, "Björk");
        assert_eq!(derived.album, "Homogenic");
        assert_eq!(derived.title, "Jóga");
        assert_eq!(derived.track, Some(5));
    }

    #[test]
    fn cover_image_search_is_case_insensitive_with_priority() {
        let names = folders(&["notes.txt", "FRONT.PNG", "Folder.jpg"]);
        assert_eq!(find_cover_image_name(&names).as_deref(), Some("Folder.jpg"));
        let with_cover = folders(&["folder.png", "Cover.JPG"]);
        assert_eq!(find_cover_image_name(&with_cover).as_deref(), Some("Cover.JPG"));
        assert_eq!(find_cover_image_name(&folders(&["song.mp3"])), None);
    }

    #[test]
    fn album_directory_skips_disc_folders() {
        assert_eq!(
            album_directory(Path::new("/music/A/B/CD1/01 - Song.mp3"), &folders(&["A", "B", "CD1"])),
            PathBuf::from("/music/A/B")
        );
        assert_eq!(
            album_directory(Path::new("/music/A/B/01 - Song.mp3"), &folders(&["A", "B"])),
            PathBuf::from("/music/A/B")
        );
    }

    #[test]
    fn album_directory_stays_at_disc_named_scan_root() {
        assert_eq!(album_directory(Path::new("/mnt/disk1/01.flac"), &[]), PathBuf::from("/mnt/disk1"));
        assert_eq!(
            album_directory(Path::new("/mnt/disk2/CD1/01.flac"), &folders(&["CD1"])),
            PathBuf::from("/mnt/disk2")
        );
    }

    fn tags_of(json: &serde_json::Value) -> super::MusicTags { parse_music_probe(json).tags }

    #[test]
    fn probe_parsing_splits_multi_valued_tags() {
        let tags = tags_of(&json!({
            "format": {"tags": {
                "ARTISTS": "First Artist; Second Artist;;First Artist;",
                "ALBUMARTISTS": " Album Artist One ; Album Artist Two ",
                "genre": "Rock; Pop;Rock",
                "ISRC": "AAA; BBB; AAA"
            }},
            "streams": []
        }));
        assert_eq!(tags.artists, folders(&["First Artist", "Second Artist"]));
        assert_eq!(tags.album_artists, folders(&["Album Artist One", "Album Artist Two"]));
        assert_eq!(tags.genres, folders(&["Rock", "Pop"]));
        assert_eq!(tags.genre.as_deref(), Some("Rock"));
        assert_eq!(tags.isrc, folders(&["AAA", "BBB"]));
    }

    #[test]
    fn probe_parsing_splits_on_nul_and_never_splits_single_artist() {
        let tags = tags_of(&json!({
            "format": {"tags": {
                "artists": "A\u{0}B",
                "artist": "Simon & Garfunkel; Duo",
                "album_artist": "AC/DC; Band"
            }},
            "streams": []
        }));
        assert_eq!(tags.artists, folders(&["A", "B"]));
        assert_eq!(tags.artist.as_deref(), Some("Simon & Garfunkel; Duo"));
        assert_eq!(tags.album_artist.as_deref(), Some("AC/DC; Band"));
        assert_eq!(tags.album_artists, folders(&["AC/DC; Band"]));
    }

    #[test]
    fn probe_parsing_falls_back_to_single_artist_values() {
        let tags = tags_of(&json!({
            "format": {"tags": {"artist": "The Artist"}},
            "streams": []
        }));
        assert_eq!(tags.artists, folders(&["The Artist"]));
        assert_eq!(tags.album_artist.as_deref(), Some("The Artist"));
        assert_eq!(tags.album_artists, folders(&["The Artist"]));
        assert!(!tags.compilation);
    }

    #[test]
    fn probe_parsing_compilation_flag_and_various_artists() {
        for (key, value) in [("TCMP", "1"), ("compilation", "true"), ("cpil", "1"), ("Compilation", "TRUE")] {
            let tags = tags_of(&json!({"format": {"tags": {key: value}}, "streams": []}));
            assert!(tags.compilation, "{key}={value}");
        }
        let zero = tags_of(&json!({"format": {"tags": {"TCMP": "0", "artist": "Someone"}}, "streams": []}));
        assert!(!zero.compilation);
        let various = tags_of(&json!({
            "format": {"tags": {"albumartist": "various artists", "artist": "Someone"}},
            "streams": []
        }));
        assert!(various.compilation);
        let artist_only = tags_of(&json!({"format": {"tags": {"artist": "Various Artists"}}, "streams": []}));
        assert!(artist_only.compilation);
        assert_eq!(artist_only.album_artist.as_deref(), Some("Various Artists"));
    }

    #[test]
    fn probe_parsing_reads_sort_names_and_misc_tags() {
        let tags = tags_of(&json!({
            "format": {"tags": {
                "TSOT": "Song Sort",
                "artistsort": "Artist Sort",
                "TSOA": "Album Sort",
                "TSO2": "Album Artist Sort",
                "TSST": "Disc Title",
                "TBPM": "128",
                "comment": "A note"
            }},
            "streams": []
        }));
        assert_eq!(tags.title_sort.as_deref(), Some("Song Sort"));
        assert_eq!(tags.artist_sort.as_deref(), Some("Artist Sort"));
        assert_eq!(tags.album_sort.as_deref(), Some("Album Sort"));
        assert_eq!(tags.album_artist_sort.as_deref(), Some("Album Artist Sort"));
        assert_eq!(tags.disc_subtitle.as_deref(), Some("Disc Title"));
        assert_eq!(tags.bpm, Some(128));
        assert_eq!(tags.comment.as_deref(), Some("A note"));

        let bad_bpm = tags_of(&json!({"format": {"tags": {"bpm": "fast"}}, "streams": []}));
        assert_eq!(bad_bpm.bpm, None);
        let zero_bpm = tags_of(&json!({"format": {"tags": {"bpm": "0"}}, "streams": []}));
        assert_eq!(zero_bpm.bpm, None);
    }

    #[test]
    fn probe_parsing_maps_musicbrainz_ids_for_vorbis() {
        let tags = tags_of(&json!({
            "format": {"tags": {
                "MUSICBRAINZ_TRACKID": "recording-1",
                "MUSICBRAINZ_RELEASETRACKID": "track-1",
                "MUSICBRAINZ_ALBUMID": "album-1",
                "MUSICBRAINZ_ARTISTID": "artist-1",
                "MUSICBRAINZ_ALBUMARTISTID": "albumartist-1",
                "MUSICBRAINZ_RELEASEGROUPID": "group-1"
            }},
            "streams": []
        }));
        assert_eq!(tags.mb_recording_id.as_deref(), Some("recording-1"));
        assert_eq!(tags.mb_track_id.as_deref(), Some("track-1"));
        assert_eq!(tags.mb_album_id.as_deref(), Some("album-1"));
        assert_eq!(tags.mb_artist_id.as_deref(), Some("artist-1"));
        assert_eq!(tags.mb_album_artist_id.as_deref(), Some("albumartist-1"));
        assert_eq!(tags.mb_release_group_id.as_deref(), Some("group-1"));
    }

    #[test]
    fn probe_parsing_maps_musicbrainz_ids_for_id3_and_mp4() {
        let tags = tags_of(&json!({
            "format": {"tags": {
                "MusicBrainz Track Id": "recording-2",
                "MusicBrainz Release Track Id": "track-2",
                "MusicBrainz Album Id": "album-2",
                "MusicBrainz Artist Id": "artist-2",
                "MusicBrainzAlbumArtistId": "albumartist-2",
                "MusicBrainz Release Group Id": "group-2",
                "MUSICBRAINZ_RECORDINGID": "unused-2"
            }},
            "streams": []
        }));
        assert_eq!(tags.mb_recording_id.as_deref(), Some("recording-2"));
        assert_eq!(tags.mb_track_id.as_deref(), Some("track-2"));
        assert_eq!(tags.mb_album_id.as_deref(), Some("album-2"));
        assert_eq!(tags.mb_artist_id.as_deref(), Some("artist-2"));
        assert_eq!(tags.mb_album_artist_id.as_deref(), Some("albumartist-2"));
        assert_eq!(tags.mb_release_group_id.as_deref(), Some("group-2"));

        let recording_only = tags_of(&json!({
            "format": {"tags": {"MUSICBRAINZ_RECORDINGID": "recording-3"}},
            "streams": []
        }));
        assert_eq!(recording_only.mb_recording_id.as_deref(), Some("recording-3"));
        assert_eq!(recording_only.mb_track_id, None);
    }

    #[test]
    fn probe_parsing_reads_replay_gain_values() {
        let tags = tags_of(&json!({
            "format": {"tags": {
                "REPLAYGAIN_TRACK_GAIN": "-6.25 dB",
                "REPLAYGAIN_TRACK_PEAK": "1.25",
                "REPLAYGAIN_ALBUM_GAIN": "+2.5 dB",
                "REPLAYGAIN_ALBUM_PEAK": "0.75 dB"
            }},
            "streams": []
        }));
        assert_eq!(
            tags.replay_gain,
            Some(ReplayGain {
                track_gain: Some(-6.25),
                track_peak: Some(1.25),
                album_gain: Some(2.5),
                album_peak: Some(0.75),
            })
        );

        let no_unit = tags_of(&json!({"format": {"tags": {"replaygain_track_gain": "-6.25"}}, "streams": []}));
        assert_eq!(no_unit.replay_gain.map(|gain| gain.track_gain), Some(Some(-6.25)));

        let malformed = tags_of(&json!({
            "format": {"tags": {
                "REPLAYGAIN_TRACK_GAIN": "loud",
                "REPLAYGAIN_TRACK_PEAK": "high",
                "REPLAYGAIN_ALBUM_GAIN": "loud\u{20ac}"
            }},
            "streams": []
        }));
        assert_eq!(malformed.replay_gain, None);
    }

    #[test]
    fn probe_parsing_falls_back_to_r128_gains() {
        let tags = tags_of(&json!({
            "format": {"tags": {"R128_TRACK_GAIN": "-1664", "R128_ALBUM_GAIN": "-1280"}},
            "streams": []
        }));
        assert_eq!(
            tags.replay_gain,
            Some(ReplayGain { track_gain: Some(-1.5), track_peak: None, album_gain: Some(0.0), album_peak: None })
        );

        let replaygan_wins = tags_of(&json!({
            "format": {"tags": {"REPLAYGAIN_TRACK_GAIN": "-6.25 dB", "R128_TRACK_GAIN": "-1664"}},
            "streams": []
        }));
        assert_eq!(replaygan_wins.replay_gain.map(|gain| gain.track_gain), Some(Some(-6.25)));

        let bad_r128 = tags_of(&json!({"format": {"tags": {"R128_TRACK_GAIN": "abc"}}, "streams": []}));
        assert_eq!(bad_r128.replay_gain, None);
    }

    #[test]
    fn probe_parsing_prefers_format_tags_over_stream_tags() {
        let tags = tags_of(&json!({
            "format": {"tags": {"title": "Format Title", "artist": "   "}},
            "streams": [{
                "codec_type": "audio",
                "tags": {"title": "Stream Title", "artist": "Stream Artist", "album": "Stream Album"}
            }]
        }));
        assert_eq!(tags.title.as_deref(), Some("Format Title"));
        assert_eq!(tags.artist.as_deref(), Some("Stream Artist"));
        assert_eq!(tags.album.as_deref(), Some("Stream Album"));

        let stream_only = tags_of(&json!({
            "streams": [{"codec_type": "audio", "tags": {"TITLE": "Stream Only", "genre": "Jazz; Blues"}}]
        }));
        assert_eq!(stream_only.title.as_deref(), Some("Stream Only"));
        assert_eq!(stream_only.genres, folders(&["Jazz", "Blues"]));
        assert_eq!(stream_only.genre.as_deref(), Some("Jazz"));
    }

    #[test]
    fn probe_parsing_lyrics_keys() {
        for (key, value) in [
            ("lyrics", "line one"),
            ("USLT", "line two"),
            ("lyrics-eng", "line three"),
            ("UNSYNCEDLYRICS", "line four"),
        ] {
            let tags = tags_of(&json!({"format": {"tags": {key: value}}, "streams": []}));
            assert_eq!(tags.lyrics.as_deref(), Some(value), "{key}");
        }
        let blank = tags_of(&json!({"format": {"tags": {"lyrics": "  "}}, "streams": []}));
        assert_eq!(blank.lyrics, None);
    }

    #[test]
    fn probe_parsing_caps_lyrics_on_char_boundary() {
        let mut long = "a".repeat(MAX_LYRICS_BYTES - 1);
        long.push('é');
        long.push_str(&"b".repeat(100));
        let tags = tags_of(&json!({"format": {"tags": {"lyrics": long}}, "streams": []}));
        let lyrics = tags.lyrics.expect("lyrics present");
        assert_eq!(lyrics.len(), MAX_LYRICS_BYTES - 1);
        assert_eq!(lyrics, "a".repeat(MAX_LYRICS_BYTES - 1));
    }

    #[test]
    fn lyrics_sidecar_matching_is_case_insensitive() {
        let names = folders(&["01 - Song.LRC", "02 - Other.lrc", "notes.txt"]);
        assert_eq!(find_lyrics_file_name(&names, "01 - Song.mp3").as_deref(), Some("01 - Song.LRC"));
        assert_eq!(find_lyrics_file_name(&names, "01 - Song.MP3").as_deref(), Some("01 - Song.LRC"));
        assert_eq!(find_lyrics_file_name(&names, "02 - Other.flac").as_deref(), Some("02 - Other.lrc"));
        assert_eq!(find_lyrics_file_name(&names, "03 - Missing.mp3"), None);
        assert_eq!(find_lyrics_file_name(&names, "01 - Song.lrc.mp3"), None);
    }

    #[test]
    fn format_prefixed_lyrics_beat_stream_exact_lyrics() {
        let tags = tags_of(&json!({
            "format": {"tags": {"lyrics-eng": "format prefixed"}},
            "streams": [{"codec_type": "audio", "tags": {"lyrics": "stream exact"}}]
        }));
        assert_eq!(tags.lyrics.as_deref(), Some("format prefixed"));
        let tags = tags_of(&json!({
            "format": {"tags": {"unsyncedlyrics-deu": "format unsynced"}},
            "streams": [{"codec_type": "audio", "tags": {"uslt": "stream uslt"}}]
        }));
        assert_eq!(tags.lyrics.as_deref(), Some("format unsynced"));
        let stream_only = tags_of(&json!({
            "format": {"tags": {"title": "Only Title"}},
            "streams": [{"codec_type": "audio", "tags": {"lyrics": "stream exact"}}]
        }));
        assert_eq!(stream_only.lyrics.as_deref(), Some("stream exact"));
    }

    #[test]
    fn bad_format_numeric_tags_fall_back_to_stream_tags() {
        let tags = tags_of(&json!({
            "format": {"tags": {"track": "bad", "disc": "bad", "date": "unknown", "bpm": "fast"}},
            "streams": [{"codec_type": "audio", "tags": {"track": "7", "disc": "2", "date": "2001", "bpm": "128"}}]
        }));
        assert_eq!(tags.track, Some(7));
        assert_eq!(tags.disc, Some(2));
        assert_eq!(tags.year, Some(2001));
        assert_eq!(tags.bpm, Some(128));
    }

    #[test]
    fn root_disc_folder_falls_back_to_unknown_album() {
        let derived = derive_music_names_from_components(&folders(&["CD1"]), "01 - Song.mp3");
        assert_eq!(derived.album, "Unknown Album");
        assert_eq!(derived.disc, Some(1));
        let nested = derive_music_names_from_components(&folders(&["Artist", "Album", "CD1"]), "01 - Song.mp3");
        assert_eq!(nested.artist, "Artist");
        assert_eq!(nested.album, "Album");
        assert_eq!(nested.disc, Some(1));
    }

    #[test]
    fn lyrics_sidecar_stem_match_is_case_sensitive() {
        let names = folders(&["song.lrc", "Song.LRC", "SONG.LrC"]);
        assert_eq!(find_lyrics_file_name(&names, "Song.mp3").as_deref(), Some("Song.LRC"));
        assert_eq!(find_lyrics_file_name(&names, "song.mp3").as_deref(), Some("song.lrc"));
        assert_eq!(find_lyrics_file_name(&names, "SONG.flac").as_deref(), Some("SONG.LrC"));
        assert_eq!(find_lyrics_file_name(&names, "SoNg.mp3"), None);
    }
}
