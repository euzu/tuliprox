//! Codec names of a transport stream, read from its program tables.

use crate::packet::{pid_from_bytes, single_packet_section, TsPacket, TS_PACKET_SIZE};

/// Codecs with their ffprobe names, in the order of the program table. Unknown ones are left out.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TsCodecs {
    pub video: Vec<&'static str>,
    pub audio: Vec<&'static str>,
}

const REGISTRATION: u8 = 0x05;

/// Private streams name their codec in a descriptor: DVB has a tag per codec, others register a format name.
fn private_audio(descriptors: &[u8]) -> Option<&'static str> {
    let mut rest = descriptors;
    while let [tag, length, tail @ ..] = rest {
        let body = tail.get(..usize::from(*length))?;
        match (*tag, body.get(..4)) {
            (0x6A, _) | (REGISTRATION, Some(b"AC-3")) => return Some("ac3"),
            (0x7A, _) | (REGISTRATION, Some(b"EAC3")) => return Some("eac3"),
            (0x7B, _) => return Some("dts"),
            (REGISTRATION, Some(b"Opus")) => return Some("opus"),
            _ => rest = &tail[usize::from(*length)..],
        }
    }
    None
}

fn collect(streams: &[u8]) -> TsCodecs {
    let mut codecs = TsCodecs::default();
    let mut rest = streams;
    while let [kind, _, _, high, low, tail @ ..] = rest {
        let length = (usize::from(high & 0x0F) << 8) | usize::from(*low);
        let descriptors = tail.get(..length).unwrap_or(tail);
        match kind {
            0x01 => codecs.video.push("mpeg1video"),
            0x02 => codecs.video.push("mpeg2video"),
            0x10 => codecs.video.push("mpeg4"),
            0x1B => codecs.video.push("h264"),
            0x24 => codecs.video.push("hevc"),
            0x03 | 0x04 => codecs.audio.push("mp2"),
            0x0F => codecs.audio.push("aac"),
            0x11 => codecs.audio.push("aac_latm"),
            0x81 => codecs.audio.push("ac3"),
            0x87 => codecs.audio.push("eac3"),
            0x06 => codecs.audio.extend(private_audio(descriptors)),
            _ => {}
        }
        rest = tail.get(length..).unwrap_or_default();
    }
    codecs
}

/// Reads the first program of `packets`, which are whole packets from a program table on.
#[must_use]
pub fn ts_codecs(packets: &[u8]) -> Option<TsCodecs> {
    let mut map_pid = None;
    for packet in packets.as_chunks::<TS_PACKET_SIZE>().0 {
        let view = TsPacket(packet);
        let pid = view.pid();
        if !view.payload_unit_start() || (pid != 0 && map_pid != Some(pid)) {
            continue;
        }
        let payload = view.payload();
        let Some(range) = single_packet_section(payload) else { continue };
        let section = &payload[range];
        let entries = section.get(8..section.len().saturating_sub(4)).unwrap_or_default();
        if pid == 0 {
            map_pid = entries
                .as_chunks::<4>()
                .0
                .iter()
                .find(|entry| entry[0] != 0 || entry[1] != 0)
                .map(|entry| pid_from_bytes(entry[2], entry[3]));
        } else if let [_, _, high, low, streams @ ..] = entries {
            let program_info = (usize::from(high & 0x0F) << 8) | usize::from(*low);
            return Some(collect(streams.get(program_info..).unwrap_or_default()));
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::splice::test_support::{pat, pmt};

    #[test]
    fn the_program_table_names_the_codecs() {
        let packets = [pat(0), pmt(0, &[(0x24, 0x100), (0x81, 0x101), (0x0F, 0x102)])].concat();
        assert_eq!(ts_codecs(&packets), Some(TsCodecs { video: vec!["hevc"], audio: vec!["ac3", "aac"] }));
        assert_eq!(ts_codecs(&pat(0)), None);
    }

    #[test]
    fn private_streams_are_told_by_their_descriptors() {
        let streams = [
            &[0x06, 0xE1, 0x01, 0xF0, 0x06, 0x0A, 0x01, 0x64, 0x6A, 0x01, 0x00][..],
            &[0x06, 0xE1, 0x02, 0xF0, 0x06, 0x05, 0x04, b'E', b'A', b'C', b'3'][..],
            &[0x06, 0xE1, 0x03, 0xF0, 0x02, 0x59, 0x00][..],
        ]
        .concat();
        assert_eq!(collect(&streams).audio, ["ac3", "eac3"]);
        assert_eq!(collect(&[0x06, 0xE1, 0x01, 0xFF, 0xFF, 0x6A]).audio, Vec::<&str>::new());
    }
}
