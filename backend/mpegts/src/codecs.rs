//! Codec names of a transport stream, read from its program tables.

use crate::packet::{pes_elementary_data, pid_from_bytes, single_packet_section, TsPacket, TS_PACKET_SIZE};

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

fn collect(streams: &[u8]) -> (TsCodecs, Vec<(usize, u16)>) {
    let mut codecs = TsCodecs::default();
    let mut mpeg_audio = Vec::new();
    let mut rest = streams;
    while let [kind, pid_high, pid_low, high, low, tail @ ..] = rest {
        let length = (usize::from(high & 0x0F) << 8) | usize::from(*low);
        let descriptors = tail.get(..length).unwrap_or(tail);
        match kind {
            0x01 => codecs.video.push("mpeg1video"),
            0x02 => codecs.video.push("mpeg2video"),
            0x10 => codecs.video.push("mpeg4"),
            0x1B => codecs.video.push("h264"),
            0x24 => codecs.video.push("hevc"),
            0x03 | 0x04 => {
                mpeg_audio.push((codecs.audio.len(), pid_from_bytes(*pid_high, *pid_low)));
                codecs.audio.push("mp2");
            }
            0x0F => codecs.audio.push("aac"),
            0x11 => codecs.audio.push("aac_latm"),
            0x81 => codecs.audio.push("ac3"),
            0x87 => codecs.audio.push("eac3"),
            0x06 => codecs.audio.extend(private_audio(descriptors)),
            _ => {}
        }
        rest = tail.get(length..).unwrap_or_default();
    }
    (codecs, mpeg_audio)
}

fn mpeg_audio_layer(header: [u8; 4]) -> Option<&'static str> {
    if header[0] != 0xFF || (header[1] & 0xE0) != 0xE0 {
        return None;
    }
    let version = (header[1] >> 3) & 0x03;
    let layer = (header[1] >> 1) & 0x03;
    let bitrate = (header[2] >> 4) & 0x0F;
    let sample_rate = (header[2] >> 2) & 0x03;
    if version == 0x01 || bitrate == 0x0F || sample_rate == 0x03 {
        return None;
    }
    match layer {
        0x01 => Some("mp3"),
        0x02 => Some("mp2"),
        _ => None,
    }
}

struct PendingAudio {
    slot: usize,
    pid: u16,
    seen_pes: bool,
    tail: [u8; 3],
    tail_len: usize,
}

fn scan_audio_bytes(entry: &mut PendingAudio, data: &[u8]) -> Option<&'static str> {
    if entry.tail_len > 0 && !data.is_empty() {
        let mut bridge = [0u8; 6];
        let head_len = data.len().min(3);
        bridge[..entry.tail_len].copy_from_slice(&entry.tail[..entry.tail_len]);
        bridge[entry.tail_len..entry.tail_len + head_len].copy_from_slice(&data[..head_len]);
        for window in bridge[..entry.tail_len + head_len].windows(4) {
            if let Some(codec) = mpeg_audio_layer([window[0], window[1], window[2], window[3]]) {
                return Some(codec);
            }
        }
    }
    for window in data.windows(4) {
        if let Some(codec) = mpeg_audio_layer([window[0], window[1], window[2], window[3]]) {
            return Some(codec);
        }
    }
    let new_len = (entry.tail_len + data.len()).min(3);
    let from_tail = new_len.saturating_sub(data.len());
    if from_tail > 0 {
        entry.tail.copy_within(entry.tail_len - from_tail..entry.tail_len, 0);
    }
    let from_data = new_len - from_tail;
    if from_data > 0 {
        entry.tail[from_tail..new_len].copy_from_slice(&data[data.len() - from_data..]);
    }
    entry.tail_len = new_len;
    None
}

fn resolve_mpeg_audio(packets: &[[u8; TS_PACKET_SIZE]], codecs: &mut TsCodecs, targets: &[(usize, u16)]) {
    let mut pending: Vec<_> = targets
        .iter()
        .map(|&(slot, pid)| PendingAudio { slot, pid, seen_pes: false, tail: [0; 3], tail_len: 0 })
        .collect();
    for packet in packets {
        let view = TsPacket(packet);
        let pid = view.pid();
        let Some(index) = pending.iter().position(|entry| entry.pid == pid) else { continue };
        if !view.has_payload() {
            continue;
        }
        let entry = &mut pending[index];
        let data = if view.payload_unit_start() {
            entry.tail_len = 0;
            let Some(es) = pes_elementary_data(view.payload()) else {
                entry.seen_pes = false;
                continue;
            };
            entry.seen_pes = true;
            es
        } else {
            if !entry.seen_pes {
                continue;
            }
            view.payload()
        };
        if let Some(codec) = scan_audio_bytes(entry, data) {
            codecs.audio[entry.slot] = codec;
            pending.swap_remove(index);
            if pending.is_empty() {
                break;
            }
        }
    }
}

/// Reads the first program of `packets`, which are whole packets from a program table on.
#[must_use]
pub fn ts_codecs(packets: &[u8]) -> Option<TsCodecs> {
    let chunks = packets.as_chunks::<TS_PACKET_SIZE>().0;
    let mut map_pid = None;
    for (index, packet) in chunks.iter().enumerate() {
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
            let (mut codecs, mpeg_audio) = collect(streams.get(program_info..).unwrap_or_default());
            if !mpeg_audio.is_empty() {
                resolve_mpeg_audio(&chunks[index + 1..], &mut codecs, &mpeg_audio);
            }
            return Some(codecs);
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
        assert_eq!(collect(&streams).0.audio, ["ac3", "eac3"]);
        assert_eq!(collect(&[0x06, 0xE1, 0x01, 0xFF, 0xFF, 0x6A]).0.audio, Vec::<&str>::new());
    }

    #[test]
    fn mpeg_audio_layer_is_told_from_the_frame_header() {
        let pes_packet = |pid: u16, pusi: bool, data: &[u8]| {
            let [high, low] = pid.to_be_bytes();
            let mut pkt = vec![0x47, if pusi { 0x40 } else { 0x00 } | (high & 0x1F), low, 0x10];
            if pusi {
                pkt.extend_from_slice(&[0x00, 0x00, 0x01, 0xC0, 0x00, 0x00, 0x80, 0x00, 0x00]);
            }
            pkt.extend_from_slice(data);
            pkt.resize(TS_PACKET_SIZE, 0xFF);
            pkt
        };
        let header_only = [pat(0), pmt(0, &[(0x03, 0x101)])].concat();
        assert_eq!(ts_codecs(&header_only).expect("codecs").audio, ["mp2"]);

        let mp3 = [pat(0), pmt(0, &[(0x03, 0x101)]), pes_packet(0x101, true, &[0xFF, 0xFB, 0x90, 0x00])].concat();
        assert_eq!(ts_codecs(&mp3).expect("codecs").audio, ["mp3"]);

        let both = [
            pat(0),
            pmt(0, &[(0x04, 0x101), (0x03, 0x102)]),
            pes_packet(0x101, true, &[0xFF, 0xFD, 0x90, 0x00]),
            pes_packet(0x102, true, &[0xFF, 0xF3, 0x90, 0x00]),
        ]
        .concat();
        assert_eq!(ts_codecs(&both).expect("codecs").audio, ["mp2", "mp3"]);

        // Frame header split across two TS packets of the same PES.
        let mut split_start = vec![0x47, 0x41, 0x01, 0x30, 173, 0x00];
        split_start.resize(6 + 172, 0xFF);
        split_start.extend_from_slice(&[0x00, 0x00, 0x01, 0xC0, 0x00, 0x00, 0x80, 0x00, 0x00, 0xFF]);
        assert_eq!(split_start.len(), TS_PACKET_SIZE);
        let split_cont = pes_packet(0x101, false, &[0xFB, 0x90, 0x00]);
        let split = [pat(0), pmt(0, &[(0x04, 0x101)]), split_start, split_cont].concat();
        assert_eq!(ts_codecs(&split).expect("codecs").audio, ["mp3"]);
    }
}
