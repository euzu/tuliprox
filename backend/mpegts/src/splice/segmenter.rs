use super::{
    pcr_clock::{PcrClock, PcrProgress},
    random_access::TsRandomAccessScanner,
};
use crate::packet::{ts_sync_offset, TsPacket, TS_PACKET_SIZE, TS_SYNC_BYTE};
use bytes::Bytes;
use std::time::Duration;

/// One part of a live stream that a player can decode on its own.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TsSegment {
    pub data: Bytes,
    pub duration: Duration,
    /// The timestamps do not continue those of the segment before.
    pub discontinuity: bool,
}

/// A place to cut, with the playing time up to there.
#[derive(Debug, Clone, Copy)]
struct CutPoint {
    position: u64,
    elapsed: Duration,
    after_jump: Duration,
}

/// Cuts a live MPEG-TS stream at its keyframes into segments for HLS.
///
/// Every segment starts at the PAT before a keyframe, so nothing is decoded or rewritten. A stream without
/// keyframes, such as radio, is cut at `longest`. Browsers stop at a segment that starts between two keyframes, so a
/// stream that has them is only cut there at `longest_group` or `max_bytes`, which bounds the memory.
pub struct TsSegmenter {
    shortest: Duration,
    longest: Duration,
    longest_group: Duration,
    max_bytes: usize,
    scanner: TsRandomAccessScanner,
    clock: PcrClock,
    /// Input that does not fill a packet yet.
    carry: Vec<u8>,
    /// Whole packets of the open segment.
    open: Vec<u8>,
    /// Stream position of the first byte in `open`.
    open_start: u64,
    /// Playing time of `open`, up to a jump of the clock.
    elapsed: Duration,
    /// Playing time after the jump.
    after_jump: Duration,
    /// Position of the last clock value before a jump whose cut is still due.
    jump: Option<u64>,
    last_clock_position: u64,
    newest_start: Option<CutPoint>,
    /// Whether `newest_start` is a keyframe. Without pictures it is only a repeated program map.
    has_keyframes: bool,
    /// Bytes before the first start point are of no use to a player.
    started: bool,
    next_is_discontinuous: bool,
}

impl TsSegmenter {
    #[must_use]
    pub fn new(shortest: Duration, longest: Duration, longest_group: Duration, max_bytes: usize) -> Self {
        Self {
            shortest,
            longest,
            longest_group,
            max_bytes: max_bytes.max(TS_PACKET_SIZE),
            scanner: TsRandomAccessScanner::new(),
            clock: PcrClock::new(),
            carry: Vec::new(),
            open: Vec::new(),
            open_start: 0,
            elapsed: Duration::ZERO,
            after_jump: Duration::ZERO,
            jump: None,
            last_clock_position: 0,
            newest_start: None,
            has_keyframes: false,
            started: false,
            next_is_discontinuous: false,
        }
    }

    /// Takes the next bytes of the stream and returns the segments they complete.
    pub fn push(&mut self, bytes: &[u8]) -> Vec<TsSegment> {
        let mut segments = Vec::new();
        self.carry.extend_from_slice(bytes);
        let input = std::mem::take(&mut self.carry);
        let mut rest = input.as_slice();
        while rest.len() >= TS_PACKET_SIZE {
            if rest[0] == TS_SYNC_BYTE {
                let (packet, next) = rest.split_at(TS_PACKET_SIZE);
                self.push_packet(packet, &mut segments);
                rest = next;
            } else {
                rest = &rest[ts_sync_offset(rest).filter(|offset| *offset > 0).unwrap_or(1)..];
            }
        }
        self.carry = rest.to_vec();
        segments
    }

    /// The remainder at the end of the stream.
    pub fn finish(&mut self) -> Option<TsSegment> {
        let end = self.cut_point(self.position());
        (self.started && !self.open.is_empty()).then(|| self.cut(end))
    }

    /// Everything taken but not returned yet, for a caller that goes on with the plain stream.
    #[must_use]
    pub fn into_rest(self) -> Vec<u8> {
        let mut rest = self.open;
        rest.extend(self.carry);
        rest
    }

    fn position(&self) -> u64 { self.open_start + self.open.len() as u64 }

    fn cut_point(&self, position: u64) -> CutPoint {
        CutPoint { position, elapsed: self.elapsed, after_jump: self.after_jump }
    }

    fn push_packet(&mut self, packet: &[u8], segments: &mut Vec<TsSegment>) {
        let position = self.position();
        self.open.extend_from_slice(packet);
        let found = self.scanner.observe(packet);
        match self.clock.observe(TsPacket(packet)) {
            PcrProgress::Advance { delta, .. } => {
                if self.jump.is_some() {
                    self.after_jump += delta;
                } else {
                    self.elapsed += delta;
                    // The clock may come in a packet of its own after the keyframe.
                    if let Some(start) = &mut self.newest_start {
                        if start.position > self.last_clock_position {
                            start.elapsed = self.elapsed;
                        }
                    }
                    self.last_clock_position = position;
                }
            }
            PcrProgress::First { .. } => self.last_clock_position = position,
            PcrProgress::Discontinuity { .. } => {
                // A further jump before the cut keeps the time counted since the first one.
                self.jump.get_or_insert(self.last_clock_position);
            }
            PcrProgress::None => {}
        }
        if let Some(position) = found {
            self.newest_start = Some(self.cut_point(position));
            self.has_keyframes = self.scanner.has_video();
        }
        if let Some(start) = self.newest_start {
            if !self.started {
                self.begin_at(start.position);
            } else if start.position > self.open_start
                && (self.elapsed >= self.shortest || self.jump.is_some_and(|jump| start.position > jump))
            {
                segments.push(self.cut(start));
            }
        }
        let longest = if self.has_keyframes { self.longest_group } else { self.longest };
        if self.elapsed + self.after_jump >= longest || self.open.len() >= self.max_bytes {
            self.started = true;
            let end = self.cut_point(self.position());
            segments.push(self.cut(end));
        }
    }

    /// Drops what came before the first start point.
    fn begin_at(&mut self, start: u64) {
        self.drain_to(start);
        self.started = true;
        self.jump = None;
        self.elapsed = Duration::ZERO;
        self.after_jump = Duration::ZERO;
    }

    fn drain_to(&mut self, position: u64) -> Vec<u8> {
        let length = usize::try_from(position.saturating_sub(self.open_start)).unwrap_or(usize::MAX);
        let rest = self.open.split_off(length.min(self.open.len()));
        self.open_start = position;
        std::mem::replace(&mut self.open, rest)
    }

    /// Ends the open segment at `point`. The time played since then belongs to the next one.
    fn cut(&mut self, point: CutPoint) -> TsSegment {
        let data = Bytes::from(self.drain_to(point.position));
        // A start point before the jump leaves the jump to the next cut.
        let crosses = self.jump.is_some_and(|jump| point.position > jump);
        let duration = if crosses {
            self.jump = None;
            self.last_clock_position = point.position;
            let before_jump = std::mem::take(&mut self.elapsed);
            self.elapsed = std::mem::take(&mut self.after_jump).saturating_sub(point.after_jump);
            before_jump + point.after_jump
        } else {
            self.elapsed = self.elapsed.saturating_sub(point.elapsed);
            point.elapsed
        };
        let discontinuity = std::mem::replace(&mut self.next_is_discontinuous, crosses);
        TsSegment { data, duration, discontinuity }
    }
}
