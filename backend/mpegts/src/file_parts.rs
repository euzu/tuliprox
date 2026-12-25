//! Cuts a finished transport stream file into parts for HLS without reading all of it.
//!
//! Only a small piece around every cut is read: its clock gives the length of the parts. Where a part begins exactly,
//! at the first keyframe after the cut, is looked up when the part is asked for.

use crate::{
    codecs::{ts_codecs, TsCodecs},
    packet::{
        find_idr_packet_offset, parse_pat_pmt_metadata, ts_sync_offset, TsPacket, CLIP_HEADER_LEN, TS_PACKET_SIZE,
    },
    splice::PCR_MODULUS,
    transport_stream_buffer::decode_pcr,
};
use std::{
    io::{Error, ErrorKind, Read, Result, Seek, SeekFrom},
    ops::Range,
    time::Duration,
};

const HEAD_BYTES: u64 = 1024 * 1024;
/// A clock value is due every 100 ms, so this holds one up to 20 Mbit/s and mostly far beyond.
const CLOCK_BYTES: u64 = 256 * 1024;
/// Read in steps when the piece above holds no clock value.
const LONGEST_CLOCK_SEARCH: u64 = 4 * 1024 * 1024;
const KEYFRAME_STEP: u64 = 1024 * 1024;
const PART_LENGTH: Duration = Duration::from_secs(8);
/// Bounds the reads for a long recording. Parts between two probes share the time between them.
const MAX_PROBES: u64 = 720;
const MAX_PARTS_PER_PROBE: u64 = 32;
/// Probes without a clock value until the search for the others is given up.
const MAX_MISSES: usize = 8;
/// Size of a part when the clock says nothing about the whole file.
const PART_BYTES: u64 = 8 * 1024 * 1024;
/// Bytes per second a recording can plausibly have.
const PLAUSIBLE_RATE: Range<u64> = 4 * 1024..32 * 1024 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TsFilePart {
    /// Where the search for the first keyframe of the part begins.
    cut: u64,
    pub duration: Duration,
    /// The timestamps do not continue those of the part before.
    pub discontinuity: bool,
}

/// The parts of a stretch of a file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TsFileParts {
    /// The program tables, which stand in front of every part.
    pub header: [u8; CLIP_HEADER_LEN],
    pub codecs: TsCodecs,
    pub parts: Vec<TsFilePart>,
    video_pid: u16,
    video_type: u8,
    end: u64,
}

fn read_at<R: Read + Seek>(file: &mut R, range: Range<u64>) -> Result<Vec<u8>> {
    file.seek(SeekFrom::Start(range.start))?;
    let mut bytes = Vec::new();
    file.take(range.end.saturating_sub(range.start)).read_to_end(&mut bytes)?;
    Ok(bytes)
}

fn whole_packets(bytes: &[u8]) -> impl DoubleEndedIterator<Item = TsPacket<'_>> {
    let start = ts_sync_offset(bytes).unwrap_or(bytes.len());
    bytes[start..].as_chunks::<TS_PACKET_SIZE>().0.iter().map(|packet| TsPacket(packet))
}

fn clock_value(packet: TsPacket<'_>, pid: Option<u16>) -> Option<(u16, u64)> {
    (packet.has_pcr() && pid.is_none_or(|pid| pid == packet.pid()))
        .then(|| (packet.pid(), decode_pcr(&packet.0[6..12])))
        // A damaged packet can hold more than the clock can show.
        .filter(|(_, value)| *value < PCR_MODULUS)
}

/// The first clock value after `from`.
fn clock_after<R: Read + Seek>(file: &mut R, from: u64, end: u64, pid: Option<u16>) -> Result<Option<(u16, u64)>> {
    let last = end.min(from.saturating_add(LONGEST_CLOCK_SEARCH));
    let mut start = from;
    while start < last {
        let stop = last.min(start + CLOCK_BYTES);
        let bytes = read_at(file, start..stop)?;
        if let Some(found) = whole_packets(&bytes).find_map(|packet| clock_value(packet, pid)) {
            return Ok(Some(found));
        }
        start = stop;
    }
    Ok(None)
}

/// The last clock value of the stretch.
fn last_clock<R: Read + Seek>(file: &mut R, stretch: &Range<u64>, pid: u16) -> Result<Option<u64>> {
    let bytes = read_at(file, stretch.start.max(stretch.end.saturating_sub(HEAD_BYTES))..stretch.end)?;
    let last = whole_packets(&bytes).rev().find_map(|packet| clock_value(packet, Some(pid)));
    Ok(last.map(|(_, value)| value))
}

/// The time between two clock values that lie `bytes` apart, when it fits a recording.
fn plausible_time(from: Option<u64>, to: Option<u64>, bytes: u64) -> Option<Duration> {
    let ticks = (to? + PCR_MODULUS - from?) % PCR_MODULUS;
    let time = Duration::from_nanos(ticks * 1_000 / 27);
    let millis = u64::try_from(time.as_millis()).ok().filter(|millis| *millis > 0)?;
    PLAUSIBLE_RATE.contains(&(bytes.saturating_mul(1000) / millis)).then_some(time)
}

impl TsFileParts {
    /// Plans the parts of `stretch`. The program tables are read from the start of the file.
    pub fn plan<R: Read + Seek>(file: &mut R, stretch: Range<u64>) -> Result<Self> {
        Self::plan_with(file, stretch, MAX_PROBES)
    }

    fn plan_with<R: Read + Seek>(file: &mut R, stretch: Range<u64>, max_probes: u64) -> Result<Self> {
        let unusable = |reason: &str| Error::new(ErrorKind::InvalidData, reason.to_string());
        let head = read_at(file, 0..HEAD_BYTES)?;
        let program = parse_pat_pmt_metadata(&head).ok_or_else(|| unusable("no program tables with a picture"))?;
        let mut header = [0; CLIP_HEADER_LEN];
        for (packet, offset) in
            header.as_chunks_mut::<TS_PACKET_SIZE>().0.iter_mut().zip([program.pat_offset, program.pmt_offset])
        {
            packet.copy_from_slice(&head[offset..offset + TS_PACKET_SIZE]);
        }
        let bytes = stretch.end.saturating_sub(stretch.start);
        if bytes < TS_PACKET_SIZE as u64 {
            return Err(unusable("nothing recorded"));
        }

        let first = clock_after(file, stretch.start, stretch.end, None)?;
        let clock_pid = first.map(|(pid, _)| pid);
        let last = match clock_pid {
            Some(pid) => last_clock(file, &stretch, pid)?,
            None => None,
        };
        let total = plausible_time(first.map(|(_, value)| value), last, bytes);
        let packets = bytes / TS_PACKET_SIZE as u64;
        let wanted =
            total.map_or(bytes.div_ceil(PART_BYTES), |total| total.as_secs() / PART_LENGTH.as_secs()).clamp(1, packets);
        let probes = wanted.min(max_probes);
        let pieces = wanted.div_ceil(probes).min(MAX_PARTS_PER_PROBE).min(packets / probes);
        let step = bytes / (probes * pieces);

        let cut = |number: u64| stretch.start + step * number;
        let mut clocks = Vec::new();
        let mut misses = if clock_pid.is_some() { 0 } else { MAX_MISSES };
        for probe in 0..probes {
            let found = if misses < MAX_MISSES {
                clock_after(file, cut(probe * pieces), stretch.end, clock_pid)?
            } else {
                None
            };
            misses += usize::from(found.is_none());
            clocks.push(found.map(|(_, value)| value));
        }
        clocks.push(last);
        let times: Vec<_> = clocks.windows(2).map(|pair| plausible_time(pair[0], pair[1], step * pieces)).collect();

        // A probe whose clock jumps takes as long as the others do on average.
        let known: Vec<_> = times.iter().flatten().collect();
        let average = u32::try_from(known.len())
            .ok()
            .filter(|count| *count > 0)
            .map_or(PART_LENGTH * u32::try_from(pieces).unwrap_or(1), |count| {
                known.iter().copied().sum::<Duration>() / count
            });
        let mut parts = Vec::new();
        let mut jumped = false;
        for (probe, time) in (0..probes).zip(&times) {
            for piece in 0..pieces {
                parts.push(TsFilePart {
                    cut: cut(probe * pieces + piece),
                    duration: time.unwrap_or(average) / u32::try_from(pieces).unwrap_or(1),
                    discontinuity: jumped,
                });
                // The jump may lie in any piece of the probe.
                jumped = time.is_none();
            }
        }
        Ok(Self {
            codecs: ts_codecs(&header).unwrap_or_default(),
            header,
            parts,
            video_pid: program.video_pid,
            video_type: program.video_stream_type,
            end: stretch.end,
        })
    }

    /// What is needed to find the bytes of a part. `None` for a number behind the last one.
    #[must_use]
    pub fn borders(&self, number: usize) -> Option<TsPartBorders> {
        let part = self.parts.get(number)?;
        let cut = |number: usize| self.parts.get(number).map_or(self.end, |part| part.cut);
        Some(TsPartBorders {
            cuts: [part.cut, cut(number + 1), cut(number + 2)],
            video_pid: self.video_pid,
            video_type: self.video_type,
        })
    }
}

/// The cuts around one part.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TsPartBorders {
    cuts: [u64; 3],
    video_pid: u16,
    video_type: u8,
}

impl TsPartBorders {
    /// The bytes of the part. Neighbours meet exactly, since both look the border up the same way.
    pub fn locate<R: Read + Seek>(&self, file: &mut R) -> Result<Range<u64>> {
        let [start, next, after] = self.cuts;
        Ok(self.border(file, start, next)?..self.border(file, next, after)?)
    }

    /// Where the part between two cuts begins: at its first keyframe, or at the first packet when it has none.
    fn border<R: Read + Seek>(&self, file: &mut R, cut: u64, limit: u64) -> Result<u64> {
        let mut start = cut;
        let mut first_packet = None;
        while start < limit {
            let bytes = read_at(file, start..limit.min(start + KEYFRAME_STEP))?;
            let Some(sync) = ts_sync_offset(&bytes) else { break };
            first_packet.get_or_insert(start + sync as u64);
            if let Some(offset) = find_idr_packet_offset(&bytes, self.video_pid, self.video_type) {
                return Ok(start + offset as u64);
            }
            // The next piece begins at a packet, so none is missed at the seam.
            let packets = (bytes.len() - sync) / TS_PACKET_SIZE * TS_PACKET_SIZE;
            if packets == 0 {
                break;
            }
            start += (sync + packets) as u64;
        }
        Ok(first_packet.unwrap_or(cut))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::splice::test_support::{h264, pat, pes_with_pcr, video_cont, video_pmt, VIDEO_PID};
    use std::io::Cursor;

    const SECOND: u64 = 27_000_000;
    const PACKETS_PER_SECOND: usize = 400;

    /// `seconds` of video with a keyframe every two seconds. The clock is the one `at` gives for a second.
    fn recording(seconds: u64, at: impl Fn(u64) -> u64) -> Vec<u8> {
        let mut file = [pat(0), video_pmt(0)].concat();
        for second in 0..seconds {
            let kind = if second % 2 == 0 { 5 } else { 1 };
            for tenth in 0..10 {
                let kind = if tenth == 0 { kind } else { 1 };
                file.extend(pes_with_pcr(VIDEO_PID, false, at(second) + SECOND / 10 * tenth, &[&h264(kind)]));
                for _ in 1..PACKETS_PER_SECOND / 10 {
                    file.extend(video_cont(false));
                }
            }
        }
        file
    }

    fn plan(file: &[u8]) -> TsFileParts {
        TsFileParts::plan(&mut Cursor::new(file), 0..file.len() as u64).expect("parts")
    }

    #[test]
    fn parts_cover_the_file_and_begin_with_a_keyframe() {
        let file = recording(60, |second| (second + 5) * SECOND);
        let planned = plan(&file);
        assert_eq!(planned.parts.len(), 7);
        assert_eq!(planned.codecs.video, ["h264"]);
        assert_eq!(planned.header.as_slice(), &file[..CLIP_HEADER_LEN]);
        let total: Duration = planned.parts.iter().map(|part| part.duration).sum();
        assert!((total.as_secs_f64() - 60.0).abs() < 0.3, "{total:?}");
        assert!(planned.parts.iter().all(|part| !part.discontinuity));

        let mut reader = Cursor::new(&file);
        let mut position = CLIP_HEADER_LEN as u64;
        for number in 0..planned.parts.len() {
            let range = planned.borders(number).expect("part").locate(&mut reader).expect("read");
            assert_eq!(range.start, position, "part {number} follows the one before");
            let start = usize::try_from(range.start).unwrap();
            assert_eq!(find_idr_packet_offset(&file[start..], VIDEO_PID, 0x1B), Some(0), "part {number}");
            position = range.end;
        }
        assert_eq!(position, file.len() as u64);
        assert_eq!(planned.borders(7), None);
    }

    #[test]
    fn a_clock_that_jumps_marks_the_part_after_it() {
        let file = recording(64, |second| if second < 30 { second * SECOND } else { (second + 100) * SECOND });
        let planned = plan(&file);
        let marked: Vec<_> = planned.parts.iter().map(|part| part.discontinuity).collect();
        assert_eq!(marked.iter().filter(|marked| **marked).count(), 1, "{marked:?}");
        assert!(planned.parts.iter().all(|part| part.duration > Duration::ZERO));
        assert!(planned.parts.iter().all(|part| part.duration < Duration::from_mins(2)));
    }

    #[test]
    fn a_long_recording_has_more_parts_than_probes() {
        let file = recording(64, |second| second * SECOND);
        let end = file.len() as u64;
        let mut reader = Cursor::new(&file);
        let planned = TsFileParts::plan_with(&mut reader, 0..end, 2).expect("parts");
        assert_eq!(planned.parts.len(), 8);
        assert!(planned.parts.iter().all(|part| part.duration.as_secs().abs_diff(8) <= 1 && !part.discontinuity));
        let ranges: Vec<_> =
            (0..8).map(|number| planned.borders(number).expect("part").locate(&mut reader).expect("read")).collect();
        assert!(ranges.windows(2).all(|pair| pair[0].end == pair[1].start && !pair[0].is_empty()));
        assert_eq!(ranges[7].end, end);
    }

    #[test]
    fn a_file_without_a_clock_is_not_searched_again_and_again() {
        struct Counting(Cursor<Vec<u8>>, u64);
        impl Read for Counting {
            fn read(&mut self, buffer: &mut [u8]) -> Result<usize> {
                let read = self.0.read(buffer)?;
                self.1 += read as u64;
                Ok(read)
            }
        }
        impl Seek for Counting {
            fn seek(&mut self, position: SeekFrom) -> Result<u64> { self.0.seek(position) }
        }
        let mut file = [pat(0), video_pmt(0)].concat();
        let packet = video_cont(false);
        while file.len() < 40 * 1024 * 1024 {
            file.extend(&packet);
        }
        let end = file.len() as u64;
        let mut reader = Counting(Cursor::new(file), 0);
        let planned = TsFileParts::plan(&mut reader, 0..end).expect("parts");
        assert_eq!(planned.parts.len(), 6);
        assert!(planned.parts.iter().all(|part| part.duration == PART_LENGTH));
        assert!(reader.1 <= HEAD_BYTES + LONGEST_CLOCK_SEARCH, "{}", reader.1);
    }

    #[test]
    fn a_damaged_clock_value_is_skipped() {
        let mut file = recording(40, |second| second * SECOND);
        let first = CLIP_HEADER_LEN;
        assert!(clock_value(TsPacket(file[first..first + TS_PACKET_SIZE].try_into().unwrap()), None).is_some());
        file[first + 6..first + 12].fill(0xFF);
        assert_eq!(clock_value(TsPacket(file[first..first + TS_PACKET_SIZE].try_into().unwrap()), None), None);
        assert!(plan(&file).parts.iter().all(|part| !part.discontinuity));
    }

    #[test]
    fn a_clock_that_wraps_goes_on() {
        let file = recording(40, |second| (PCR_MODULUS - 20 * SECOND + second * SECOND) % PCR_MODULUS);
        let planned = plan(&file);
        assert_eq!(planned.parts.len(), 4);
        assert!(planned.parts.iter().all(|part| !part.discontinuity));
    }

    #[test]
    fn a_stretch_keeps_to_its_bytes() {
        let file = recording(60, |second| second * SECOND);
        let packet = TS_PACKET_SIZE as u64;
        let stretch = 8_000 * packet..16_000 * packet;
        let mut reader = Cursor::new(&file);
        let planned = TsFileParts::plan(&mut reader, stretch.clone()).expect("parts");
        let first = planned.borders(0).expect("part").locate(&mut reader).expect("read");
        let last = planned.borders(planned.parts.len() - 1).expect("part").locate(&mut reader).expect("read");
        assert!(first.start >= stretch.start);
        assert_eq!(last.end, stretch.end);
        let total: Duration = planned.parts.iter().map(|part| part.duration).sum();
        assert!((total.as_secs_f64() - 20.0).abs() < 0.3, "{total:?}");
    }

    #[test]
    fn a_file_without_a_picture_is_refused() {
        for file in [Vec::new(), vec![0; 4096], pat(0)] {
            let end = file.len() as u64;
            assert!(TsFileParts::plan(&mut Cursor::new(file), 0..end).is_err());
        }
    }
}
