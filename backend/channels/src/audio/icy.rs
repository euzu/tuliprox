//! ICY metadata interleaving for progressive HTTP streams.
//!
//! After every `metaint` audio bytes the stream carries one metadata
//! block: a length byte counting 16-byte blocks, then the block text
//! `StreamTitle='<title>';` padded with zero bytes to a multiple of 16.
//! A title that did not change since the last block sends a zero-length
//! block (the length byte alone), so steady playback costs one byte per
//! interval.

/// Default ICY metadata interval in audio bytes.
pub const DEFAULT_METAINT: usize = 16_000;

/// Largest metadata block the length byte can describe: 255 blocks of 16.
pub const MAX_METADATA_BYTES: usize = 255 * 16;

const TITLE_PREFIX: &str = "StreamTitle='";
const TITLE_SUFFIX: &str = "';";

/// Largest title payload that fits one block with its wrapper.
pub const MAX_TITLE_BYTES: usize = MAX_METADATA_BYTES - TITLE_PREFIX.len() - TITLE_SUFFIX.len();

/// Removes characters that would break the `StreamTitle='...';` format or
/// the HTTP header around it: quotes, semicolons, and control characters.
pub fn sanitize_title(title: &str) -> String {
    title.chars().filter(|c| *c != '\'' && *c != ';' && !c.is_control()).collect()
}

/// Cuts a title to at most `max_bytes` bytes on a char boundary.
pub(crate) fn cap_title(title: &str, max_bytes: usize) -> &str {
    if title.len() <= max_bytes {
        return title;
    }
    let mut end = max_bytes;
    while end > 0 && !title.is_char_boundary(end) {
        end -= 1;
    }
    &title[..end]
}

fn append_metadata_block(out: &mut Vec<u8>, title: &str) {
    let block = metadata_block(title);
    let blocks = block.len() / 16;
    out.push(u8::try_from(blocks).unwrap_or(u8::MAX));
    out.extend_from_slice(&block);
}

/// Builds one metadata block (without the length byte) for a title.
pub fn metadata_block(title: &str) -> Vec<u8> {
    let capped = cap_title(title, MAX_TITLE_BYTES);
    let mut block = Vec::with_capacity(TITLE_PREFIX.len() + capped.len() + TITLE_SUFFIX.len());
    block.extend_from_slice(TITLE_PREFIX.as_bytes());
    block.extend_from_slice(capped.as_bytes());
    block.extend_from_slice(TITLE_SUFFIX.as_bytes());
    let padding = (16 - block.len() % 16) % 16;
    block.resize(block.len() + padding, 0);
    block
}

/// Stateful interleaver. Feed audio chunks with their current track tag;
/// each call returns the bytes to write to the client (audio plus any
/// metadata blocks that fell due inside the chunk).
#[derive(Debug, Clone)]
pub struct IcyInterleaver {
    metaint: usize,
    since_metadata: usize,
    /// Sanitized title from the most recent chunk tag.
    pending_title: Option<String>,
    /// Title sent in the last emitted block; `None` means nothing sent yet.
    sent_title: Option<String>,
}

impl IcyInterleaver {
    pub fn new(metaint: usize) -> Self { Self { metaint, since_metadata: 0, pending_title: None, sent_title: None } }

    pub fn metaint(&self) -> usize { self.metaint }

    /// Interleaves one audio chunk. The chunk tag becomes the pending
    /// title at once, so a tag change inside a chunk lands on the next
    /// metadata boundary inside that same chunk.
    pub fn push(&mut self, data: &[u8], tag: Option<&str>) -> Vec<u8> {
        if self.metaint == 0 {
            self.update_title(tag);
            return data.to_vec();
        }
        self.update_title(tag);
        let mut out = Vec::with_capacity(data.len() + 64);
        let mut rest = data;
        while !rest.is_empty() {
            let room = self.metaint - self.since_metadata;
            let take = room.min(rest.len());
            out.extend_from_slice(&rest[..take]);
            rest = &rest[take..];
            self.since_metadata += take;
            if self.since_metadata == self.metaint {
                self.since_metadata = 0;
                self.push_metadata(&mut out);
                // A boundary exactly at the end of the chunk still emits
                // its block; the loop then sees empty rest and stops.
                if rest.is_empty() {
                    break;
                }
            }
        }
        out
    }

    /// Interleaves one tagged chunk slice.
    pub fn push_chunk(&mut self, data: &[u8], tag: Option<&str>) -> Vec<u8> { self.push(data, tag) }

    fn update_title(&mut self, tag: Option<&str>) {
        let Some(tag) = tag else { return };
        // The common case is the same clean tag again: skip the alloc.
        if self.pending_title.as_deref() == Some(tag) {
            return;
        }
        // An explicit empty tag stays pending as Some("") so the next
        // boundary can clear a previously sent title instead of leaving
        // the stale one on clients.
        self.pending_title = Some(sanitize_title(tag));
    }

    fn push_metadata(&mut self, out: &mut Vec<u8>) {
        let Some(title) = self.pending_title.as_deref() else {
            out.push(0);
            return;
        };
        if title.is_empty() {
            if self.sent_title.is_none() {
                out.push(0);
                return;
            }
            append_metadata_block(out, "");
            self.sent_title = None;
            return;
        }
        if self.sent_title.as_deref() == Some(title) {
            out.push(0);
            return;
        }
        append_metadata_block(out, title);
        self.sent_title = Some(title.to_string());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn audio(byte: u8, count: usize) -> Vec<u8> { vec![byte; count] }

    #[test]
    fn first_boundary_carries_the_title_block() {
        let mut icy = IcyInterleaver::new(16_000);
        let out = icy.push(&audio(b'A', 16_000), Some("Artist - Song"));
        // "StreamTitle='Artist - Song';" is 13 + 13 + 2 = 28 bytes, padded to 32.
        assert_eq!(out.len(), 16_000 + 1 + 32);
        assert_eq!(&out[..16_000], audio(b'A', 16_000).as_slice());
        assert_eq!(out[16_000], 2);
        let block = &out[16_001..];
        assert_eq!(&block[..28], b"StreamTitle='Artist - Song';");
        assert_eq!(&block[28..], &[0u8; 4]);
    }

    #[test]
    fn block_lands_exactly_at_the_metaint_position() {
        let mut icy = IcyInterleaver::new(16_000);
        let first = icy.push(&audio(b'A', 15_999), Some("One"));
        assert_eq!(first, audio(b'A', 15_999));
        let second = icy.push(&audio(b'B', 2), Some("One"));
        // One more audio byte completes the interval, then the block,
        // then the second B resumes after it.
        assert_eq!(second[0], b'B');
        assert_eq!(second[1], 2);
        let block = &second[2..34];
        assert_eq!(&block[..18], b"StreamTitle='One';");
        assert_eq!(&block[18..], &[0u8; 14]);
        assert_eq!(&second[34..], b"B");
    }

    #[test]
    fn unchanged_title_sends_a_zero_length_block() {
        let mut icy = IcyInterleaver::new(16_000);
        let _ = icy.push(&audio(b'A', 16_000), Some("Same"));
        let out = icy.push(&audio(b'A', 16_000), Some("Same"));
        assert_eq!(out.len(), 16_001);
        assert_eq!(out[16_000], 0);
    }

    #[test]
    fn no_title_ever_sends_zero_length_blocks() {
        let mut icy = IcyInterleaver::new(16_000);
        let out = icy.push(&audio(b'A', 16_000), None);
        assert_eq!(out.len(), 16_001);
        assert_eq!(out[16_000], 0);
    }

    #[test]
    fn changed_title_is_sent_at_the_next_boundary_only() {
        let mut icy = IcyInterleaver::new(16_000);
        let _ = icy.push(&audio(b'A', 16_000), Some("First"));
        let out = icy.push(&audio(b'A', 16_000), Some("Second"));
        assert_eq!(out[16_000], 2);
        let block = &out[16_001..16_033];
        assert_eq!(&block[..21], b"StreamTitle='Second';");
        // And the following interval is quiet again.
        let out = icy.push(&audio(b'A', 16_000), Some("Second"));
        assert_eq!(out[16_000], 0);
    }

    #[test]
    fn title_change_mid_chunk_lands_on_the_next_boundary() {
        let mut icy = IcyInterleaver::new(16_000);
        let _ = icy.push(&audio(b'A', 16_000), Some("First"));
        // Half an interval passes under the old tag, then a chunk with
        // the new tag crosses the boundary 8_000 bytes into itself; that
        // boundary already announces the new title.
        let _ = icy.push(&audio(b'A', 8_000), Some("First"));
        let out = icy.push(&audio(b'B', 9_000), Some("Second"));
        assert_eq!(out.len(), 9_000 + 1 + 32);
        assert_eq!(&out[..8_000], audio(b'B', 8_000).as_slice());
        assert_eq!(out[8_000], 2);
        let block = &out[8_001..8_033];
        assert_eq!(&block[..21], b"StreamTitle='Second';");
        assert_eq!(&out[8_033..], audio(b'B', 1_000).as_slice());
    }

    #[test]
    fn title_is_sanitized() {
        assert_eq!(sanitize_title("A'B;C\nD\tE\x01F"), "ABCDEF");
        assert_eq!(sanitize_title("keep - spaces.and-dots"), "keep - spaces.and-dots");
        let mut icy = IcyInterleaver::new(4);
        let out = icy.push(b"aaaa", Some("It's; a\ntest"));
        // Sanitized title "Its atest" (9 bytes) -> block 13 + 9 + 2 = 24 -> 32.
        assert_eq!(out.len(), 4 + 1 + 32);
        assert_eq!(out[4], 2);
        assert_eq!(&out[5..5 + 24], b"StreamTitle='Its atest';");
    }

    #[test]
    fn long_title_is_capped_to_one_maximum_block() {
        let title = "x".repeat(10_000);
        let block = metadata_block(&title);
        assert_eq!(block.len(), MAX_METADATA_BYTES);
        assert!(block.starts_with(b"StreamTitle='"));
        assert_eq!(&block[MAX_METADATA_BYTES - 2..], b"';");
        // The capped title payload is exact.
        assert_eq!(MAX_TITLE_BYTES, 255 * 16 - 15);
        let payload = &block[13..13 + MAX_TITLE_BYTES];
        assert_eq!(payload, "x".repeat(MAX_TITLE_BYTES).as_bytes());
    }

    #[test]
    fn cap_respects_utf8_char_boundaries() {
        // 2-byte chars: the cap is odd, so one byte of room stays unused
        // and no padding is needed beyond the wrapper alignment.
        let title = "é".repeat(3_000);
        let block = metadata_block(&title);
        let text = String::from_utf8(block.iter().take_while(|b| **b != 0).copied().collect()).unwrap();
        assert_eq!(text, format!("StreamTitle='{}';", "é".repeat(MAX_TITLE_BYTES / 2)));
    }

    #[test]
    fn empty_title_clears_the_sent_title() {
        let mut icy = IcyInterleaver::new(16_000);
        let _ = icy.push(&audio(b'A', 16_000), Some("Pink Floyd - Time"));
        let out = icy.push(&audio(b'A', 16_000), Some(""));
        // metadata_block("") is StreamTitle=''; padded to 16 bytes.
        assert_eq!(out.len(), 16_000 + 1 + 16);
        assert_eq!(out[16_000], 1);
        assert_eq!(&out[16_001..16_017], b"StreamTitle='';\0");
        // A following empty title is unchanged again.
        let out = icy.push(&audio(b'A', 16_000), Some(""));
        assert_eq!(out.len(), 16_001);
        assert_eq!(out[16_000], 0);
        // And a real title is announced again after the clear.
        let out = icy.push(&audio(b'A', 16_000), Some("Next"));
        assert_eq!(out[16_000], 2);
        assert_eq!(&out[16_001..16_001 + 19], b"StreamTitle='Next';");
    }

    #[test]
    fn zero_metaint_passes_audio_through() {
        let mut icy = IcyInterleaver::new(0);
        assert_eq!(icy.push(b"abc", Some("T")), b"abc");
    }

    #[test]
    fn multiple_boundaries_in_one_chunk() {
        let mut icy = IcyInterleaver::new(4);
        let out = icy.push(&audio(b'A', 12), Some("T"));
        // Block for "StreamTitle='T';" is 16 bytes -> length byte 1.
        assert_eq!(out.len(), 12 + 3 * (1 + 16) - 32);
        assert_eq!(out[4], 1);
        assert_eq!(&out[5..21], b"StreamTitle='T';");
        assert_eq!(&out[21..25], b"AAAA");
        assert_eq!(out[25], 0);
        assert_eq!(&out[26..30], b"AAAA");
        assert_eq!(out[30], 0);
    }
}
