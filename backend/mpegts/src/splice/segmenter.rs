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

/// Cuts a live MPEG-TS stream at its keyframes into segments for HLS.
///
/// Every segment starts at the PAT before a keyframe, so nothing is decoded or rewritten. A stream without
/// keyframes, such as radio, or with very rare ones is cut at `longest` or `max_bytes`, which bounds the memory.
pub struct TsSegmenter {
    shortest: Duration,
    longest: Duration,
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
    newest_start: Option<u64>,
    /// Bytes before the first start point are of no use to a player.
    started: bool,
    next_is_discontinuous: bool,
}

impl TsSegmenter {
    #[must_use]
    pub fn new(shortest: Duration, longest: Duration, max_bytes: usize) -> Self {
        Self {
            shortest,
            longest,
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
        let end = self.position();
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

    fn push_packet(&mut self, packet: &[u8], segments: &mut Vec<TsSegment>) {
        let position = self.position();
        self.open.extend_from_slice(packet);
        if let Some(start) = self.scanner.observe(packet) {
            self.newest_start = Some(start);
        }
        match self.clock.observe(TsPacket(packet)) {
            PcrProgress::Advance { delta, .. } => {
                if self.jump.is_some() {
                    self.after_jump += delta;
                } else {
                    self.elapsed += delta;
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
        if let Some(start) = self.newest_start {
            if !self.started {
                self.begin_at(start);
            } else if start > self.open_start
                && (self.elapsed >= self.shortest || self.jump.is_some_and(|jump| start > jump))
            {
                segments.push(self.cut(start));
            }
        }
        if self.elapsed + self.after_jump >= self.longest || self.open.len() >= self.max_bytes {
            self.started = true;
            let end = self.position();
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

    fn cut(&mut self, position: u64) -> TsSegment {
        let data = Bytes::from(self.drain_to(position));
        // A start point before the jump leaves the jump to the next cut.
        let crosses = self.jump.is_some_and(|jump| position > jump);
        let mut duration = std::mem::take(&mut self.elapsed);
        if crosses {
            duration += std::mem::take(&mut self.after_jump);
        }
        let discontinuity = std::mem::replace(&mut self.next_is_discontinuous, crosses);
        if crosses {
            self.jump = None;
            self.last_clock_position = position;
        }
        TsSegment { data, duration, discontinuity }
    }
}
