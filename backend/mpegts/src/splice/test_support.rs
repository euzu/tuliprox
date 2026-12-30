#![allow(clippy::cast_possible_truncation, reason = "test builders write PIDs and lengths into single bytes")]

use crate::{
    packet::{mpeg2_crc32, TS_PACKET_SIZE},
    transport_stream_buffer::{decode_timestamp, decode_valid_pcr, encode_pcr, encode_timestamp},
};
use bytes::Bytes;

pub(crate) const PMT_PID: u16 = 0x1000;
pub(crate) const RADIO_PMT_PID: u16 = 0x1001;
pub(crate) const VIDEO_PID: u16 = 0x100;
pub(crate) const AUDIO_PID: u16 = 0x101;
pub(crate) const H264: u8 = 0x1B;
pub(crate) const HEVC: u8 = 0x24;
pub(crate) const MPEG2: u8 = 0x02;
pub(crate) const AAC: u8 = 0x0F;

/// One TS packet. With `af_flags` the adaptation field fills the room the payload leaves;
/// without, the payload is padded with 0xFF to 184 bytes.
pub(crate) fn ts(pid: u16, pusi: bool, af_flags: Option<u8>, payload: &[u8]) -> Vec<u8> {
    let mut packet = vec![0x47, (if pusi { 0x40 } else { 0 }) | ((pid >> 8) as u8 & 0x1F), pid as u8];
    if let Some(flags) = af_flags {
        let af_len = 184 - 1 - payload.len();
        assert!(af_len >= 1);
        packet.push(0x30);
        packet.push(af_len as u8);
        packet.push(flags);
        packet.extend(std::iter::repeat_n(0xFF, af_len - 1));
        packet.extend_from_slice(payload);
    } else {
        packet.push(0x10);
        packet.extend_from_slice(payload);
        packet.resize(TS_PACKET_SIZE, 0xFF);
    }
    assert_eq!(packet.len(), TS_PACKET_SIZE);
    packet
}

/// One TS packet carrying only an adaptation field with a PCR.
pub(crate) fn pcr_packet(pid: u16, pcr_27mhz: u64) -> Vec<u8> {
    let base = pcr_27mhz / 300;
    let ext = pcr_27mhz % 300;
    let mut packet = vec![0x47, (pid >> 8) as u8 & 0x1F, pid as u8, 0x20, 183, 0x10];
    packet.extend([
        (base >> 25) as u8,
        (base >> 17) as u8,
        (base >> 9) as u8,
        (base >> 1) as u8,
        (((base & 1) << 7) as u8) | 0x7E | ((ext >> 8) as u8),
        ext as u8,
    ]);
    packet.resize(TS_PACKET_SIZE, 0xFF);
    packet
}

/// One TS packet carrying an adaptation field with raw PCR base, extension, and discontinuity flag.
pub(crate) fn pcr_packet_raw(pid: u16, base: u64, ext: u16, discontinuity: bool) -> Vec<u8> {
    let mut packet = vec![0x47, (pid >> 8) as u8 & 0x1F, pid as u8, 0x20, 183];
    let flags = if discontinuity { 0x90 } else { 0x10 };
    packet.push(flags);
    packet.extend([
        (base >> 25) as u8,
        (base >> 17) as u8,
        (base >> 9) as u8,
        (base >> 1) as u8,
        (((base & 1) << 7) as u8) | 0x7E | ((ext >> 8) as u8 & 1),
        ext as u8,
    ]);
    packet.resize(TS_PACKET_SIZE, 0xFF);
    packet
}

pub(crate) fn finish_section(mut section: Vec<u8>) -> Vec<u8> {
    let length = section.len() - 3 + 4;
    section[1] = 0xB0 | ((length >> 8) as u8 & 0x0F);
    section[2] = length as u8;
    let crc = mpeg2_crc32(&section);
    section.extend_from_slice(&crc.to_be_bytes());
    section
}

pub(crate) fn pat_section(version: u8, program: u16, pmt_pid: u16) -> Vec<u8> {
    let section = vec![
        0x00,
        0,
        0,
        0x00,
        0x01,
        0xC1 | (version << 1),
        0x00,
        0x00,
        (program >> 8) as u8,
        program as u8,
        0xE0 | (pmt_pid >> 8) as u8,
        pmt_pid as u8,
    ];
    finish_section(section)
}

pub(crate) fn pmt_section(version: u8, program: u16, streams: &[(u8, u16)]) -> Vec<u8> {
    let pcr_pid = streams.first().map_or(0x1FFF, |(_, pid)| *pid);
    let mut section = vec![
        0x02,
        0,
        0,
        (program >> 8) as u8,
        program as u8,
        0xC1 | (version << 1),
        0x00,
        0x00,
        0xE0 | (pcr_pid >> 8) as u8,
        pcr_pid as u8,
        0xF0,
        0x00,
    ];
    for (stream_type, pid) in streams {
        section.extend([*stream_type, 0xE0 | (pid >> 8) as u8, *pid as u8, 0xF0, 0x00]);
    }
    finish_section(section)
}

pub(crate) fn psi(pid: u16, section: &[u8]) -> Vec<u8> {
    let mut payload = vec![0x00];
    payload.extend_from_slice(section);
    ts(pid, true, None, &payload)
}

pub(crate) fn pat(version: u8) -> Vec<u8> { psi(0, &pat_section(version, 1, PMT_PID)) }

/// PAT announcing a video program on `PMT_PID` and a radio program on `RADIO_PMT_PID`.
pub(crate) fn two_program_pat() -> Vec<u8> {
    let section = vec![0x00, 0, 0, 0x00, 0x01, 0xC1, 0x00, 0x00, 0x00, 0x01, 0xF0, 0x00, 0x00, 0x02, 0xF0, 0x01];
    psi(0, &finish_section(section))
}

pub(crate) fn radio_pmt() -> Vec<u8> { psi(RADIO_PMT_PID, &pmt_section(0, 2, &[(AAC, 0x201)])) }

pub(crate) fn pmt(version: u8, streams: &[(u8, u16)]) -> Vec<u8> { psi(PMT_PID, &pmt_section(version, 1, streams)) }

pub(crate) fn video_pmt(version: u8) -> Vec<u8> { pmt(version, &[(H264, VIDEO_PID), (AAC, AUDIO_PID)]) }

/// PES start on `pid` whose elementary data holds NAL units of the given header bytes.
pub(crate) fn pes(pid: u16, rai: bool, af: bool, nal_headers: &[&[u8]]) -> Vec<u8> {
    let mut payload = vec![0x00, 0x00, 0x01, 0xE0, 0x00, 0x00, 0x80, 0x80, 0x05, 0x21, 0x00, 0x01, 0x00, 0x01];
    for header in nal_headers {
        payload.extend_from_slice(&[0x00, 0x00, 0x00, 0x01]);
        payload.extend_from_slice(header);
        payload.extend_from_slice(&[0x88, 0x84]);
    }
    let flags = if rai {
        Some(0x40)
    } else if af {
        Some(0x00)
    } else {
        None
    };
    ts(pid, true, flags, &payload)
}

/// PES start on `pid` with an adaptation field containing PCR and optionally RAI flag.
pub(crate) fn pes_with_pcr(pid: u16, rai: bool, pcr_27mhz: u64, nal_headers: &[&[u8]]) -> Vec<u8> {
    let mut payload = vec![0x00, 0x00, 0x01, 0xE0, 0x00, 0x00, 0x80, 0x80, 0x05, 0x21, 0x00, 0x01, 0x00, 0x01];
    for header in nal_headers {
        payload.extend_from_slice(&[0x00, 0x00, 0x00, 0x01]);
        payload.extend_from_slice(header);
        payload.extend_from_slice(&[0x88, 0x84]);
    }
    let mut packet = vec![0x47, 0x40 | ((pid >> 8) as u8 & 0x1F), pid as u8, 0x30];
    let af_len = 184 - 1 - payload.len();
    assert!(af_len >= 7, "room for PCR in adaptation field");
    packet.push(af_len as u8);
    let flags = if rai { 0x50 } else { 0x10 };
    packet.push(flags);
    let base = pcr_27mhz / 300;
    let ext = pcr_27mhz % 300;
    packet.extend([
        (base >> 25) as u8,
        (base >> 17) as u8,
        (base >> 9) as u8,
        (base >> 1) as u8,
        (((base & 1) << 7) as u8) | 0x7E | ((ext >> 8) as u8),
        ext as u8,
    ]);
    packet.extend(std::iter::repeat_n(0xFF, af_len - 7));
    packet.extend_from_slice(&payload);
    assert_eq!(packet.len(), TS_PACKET_SIZE);
    packet
}

pub(crate) fn pes_with_pts_dts(
    pid: u16,
    rai: bool,
    af: bool,
    pts_90khz: u64,
    dts_90khz: Option<u64>,
    pcr_27mhz: Option<u64>,
    nal_headers: &[&[u8]],
) -> Vec<u8> {
    let mut pts_bytes = encode_timestamp(pts_90khz);
    pts_bytes[0] = (pts_bytes[0] & 0x0F) | if dts_90khz.is_some() { 0x30 } else { 0x20 };
    let mut payload = vec![
        0x00,
        0x00,
        0x01,
        0xE0,
        0x00,
        0x00,
        0x80,
        if dts_90khz.is_some() { 0xC0 } else { 0x80 },
        if dts_90khz.is_some() { 10 } else { 5 },
    ];
    payload.extend_from_slice(&pts_bytes);
    if let Some(dts) = dts_90khz {
        let mut dts_bytes = encode_timestamp(dts);
        dts_bytes[0] = (dts_bytes[0] & 0x0F) | 0x10;
        payload.extend_from_slice(&dts_bytes);
    }
    for header in nal_headers {
        payload.extend_from_slice(&[0x00, 0x00, 0x00, 0x01]);
        payload.extend_from_slice(header);
        payload.extend_from_slice(&[0x88, 0x84]);
    }
    if let Some(pcr) = pcr_27mhz {
        let mut packet = vec![0x47, 0x40 | ((pid >> 8) as u8 & 0x1F), pid as u8, 0x30];
        let af_len = 184 - 1 - payload.len();
        assert!(af_len >= 7, "room for PCR in adaptation field");
        packet.push(af_len as u8);
        packet.push(if rai { 0x50 } else { 0x10 });
        packet.extend_from_slice(&encode_pcr(pcr));
        packet.extend(std::iter::repeat_n(0xFF, af_len - 7));
        packet.extend_from_slice(&payload);
        assert_eq!(packet.len(), TS_PACKET_SIZE);
        packet
    } else {
        let flags = if rai {
            Some(0x40)
        } else if af {
            Some(0x00)
        } else {
            None
        };
        ts(pid, true, flags, &payload)
    }
}

/// Packet with `AFC = 0b11` and a zero-length adaptation field, carrying payload.
pub(crate) fn ts_with_zero_adaptation_len(pid: u16, pusi: bool, payload: &[u8]) -> Vec<u8> {
    let mut packet = vec![0x47, (if pusi { 0x40 } else { 0 }) | ((pid >> 8) as u8 & 0x1F), pid as u8, 0x30, 0x00];
    packet.extend_from_slice(payload);
    packet.resize(TS_PACKET_SIZE, 0xFF);
    assert_eq!(packet.len(), TS_PACKET_SIZE);
    packet
}

pub(crate) fn cc_of(packet: &[u8]) -> u8 { packet[3] & 0x0F }

pub(crate) fn decode_pcr_of(packet: &[u8]) -> Option<u64> {
    if packet.len() < 12 || packet[3] & 0x20 == 0 || usize::from(packet[4]) < 7 || packet[5] & 0x10 == 0 {
        return None;
    }
    decode_valid_pcr(&packet[6..12])
}

pub(crate) fn decode_pes_pts_dts(packet: &[u8]) -> Option<(u64, Option<u64>)> {
    let afc = (packet[3] >> 4) & 0b11;
    let payload_offset = match afc {
        0b01 => 4,
        0b11 => 5 + usize::from(packet[4]),
        _ => return None,
    };
    if packet[1] & 0x40 == 0 {
        return None;
    }
    let payload = packet.get(payload_offset..)?;
    if payload.len() < 14 || !payload.starts_with(&[0x00, 0x00, 0x01]) || (payload[6] & 0xC0) != 0x80 {
        return None;
    }
    let check = |bytes: &[u8], prefix: u8| {
        bytes.len() >= 5 && bytes[0] >> 4 == prefix && bytes[0] & 1 == 1 && bytes[2] & 1 == 1 && bytes[4] & 1 == 1
    };
    match (payload[7] >> 6) & 0b11 {
        0b10 if usize::from(payload[8]) >= 5 => {
            let bytes = payload.get(9..14)?;
            check(bytes, 0x02).then(|| (decode_timestamp(bytes), None))
        }
        0b11 if usize::from(payload[8]) >= 10 && payload.len() >= 19 => {
            let pts_bytes = payload.get(9..14)?;
            let dts_bytes = payload.get(14..19)?;
            if !check(pts_bytes, 0x03) || !check(dts_bytes, 0x01) {
                return None;
            }
            Some((decode_timestamp(pts_bytes), Some(decode_timestamp(dts_bytes))))
        }
        _ => None,
    }
}

pub(crate) fn h264(nal_type: u8) -> Vec<u8> { vec![0x60 | nal_type] }

pub(crate) fn hevc(nal_type: u8) -> Vec<u8> { vec![nal_type << 1, 0x01] }

pub(crate) fn mpeg2(header: u8) -> Vec<u8> { vec![header] }

pub(crate) fn video_cont(af: bool) -> Vec<u8> { ts(VIDEO_PID, false, af.then_some(0x00), &[0x11; 100]) }

pub(crate) fn join(packets: &[Vec<u8>]) -> Bytes { Bytes::from(packets.concat()) }

pub(crate) fn packets(bytes: &[u8]) -> Vec<&[u8]> {
    assert_eq!(bytes.len() % TS_PACKET_SIZE, 0, "output is whole packets");
    bytes.chunks(TS_PACKET_SIZE).collect()
}

pub(crate) fn pid_of(packet: &[u8]) -> u16 { (u16::from(packet[1] & 0x1F) << 8) | u16::from(packet[2]) }
