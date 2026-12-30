use super::{
    live_edge::{TrimOutput, TsLiveEdgeTrim},
    pcr_clock::{PcrClock, PcrProgress},
    program_map::{ProgramMap, PAT_PID, PAT_TABLE_ID, PMT_TABLE_ID},
};
use crate::{
    packet::{
        es_has_keyframe, is_idr_start, pes_elementary_data, rewrite_section_version, section_version,
        single_packet_section, ts_sync_offset, TsPacket, KEYFRAME_SCAN_BYTES, NULL_PID, TS_PACKET_SIZE, TS_SYNC_BYTE,
    },
    transport_stream_buffer::{
        add_pcr_offset_27mhz, add_pts_dts_offset, append_finite_discontinuity_packet, decode_timestamp,
        decode_valid_pcr, encode_pcr, encode_timestamp, forward_clock_distance_90khz, pcr_offset_27mhz,
        pes_stream_id_has_optional_header, MAX_PTS_DTS,
    },
};
use bytes::{Buf, Bytes, BytesMut};
use std::{
    collections::HashMap,
    time::{Duration, Instant},
};

const MIN_SPLICE_CLOCK_GAP_90KHZ: u64 = 3_600;
const HALF_PTS_DTS_CYCLE: u64 = MAX_PTS_DTS / 2;
const PES_TS_HEADER_MAX_BYTES: usize = 19;
const MAX_PENDING_PES_PIDS: usize = 16;
const MAX_SPLIT_PES_HOLD_PACKETS: usize = 256;

enum RebaseState {
    None,
    Pending { prev_pcr_27mhz: Option<u64>, prev_max_ts_90khz: Option<u64> },
    Active { offset_90khz: u64, offset_27mhz: u64 },
}

fn extract_valid_pcr(view: TsPacket<'_>) -> Option<u64> {
    if !view.has_pcr() {
        return None;
    }
    view.0.get(6..12).and_then(decode_valid_pcr)
}

fn pcr_27mhz_ceil_90khz(pcr_27mhz: u64) -> u64 {
    add_pts_dts_offset(pcr_27mhz / 300, u64::from(!pcr_27mhz.is_multiple_of(300)))
}

#[derive(Clone, Copy)]
struct PesTimestampField {
    offsets: [usize; 5],
    value: u64,
    prefix: u8,
}

struct CompletedPes {
    start_packet: usize,
    finish_packet: usize,
    pts: PesTimestampField,
    dts: Option<PesTimestampField>,
}

enum PesHeaderStep {
    NeedMore,
    Reject,
    Complete(CompletedPes),
}

struct PendingPesHeader {
    start_packet: usize,
    bytes: [u8; PES_TS_HEADER_MAX_BYTES],
    offsets: [usize; PES_TS_HEADER_MAX_BYTES],
    len: usize,
    expected_len: Option<usize>,
}

impl PendingPesHeader {
    fn new(start_packet: usize) -> Self {
        Self {
            start_packet,
            bytes: [0; PES_TS_HEADER_MAX_BYTES],
            offsets: [0; PES_TS_HEADER_MAX_BYTES],
            len: 0,
            expected_len: None,
        }
    }

    fn append(&mut self, payload: &[u8], payload_start: usize, finish_packet: usize) -> PesHeaderStep {
        for (index, &byte) in payload.iter().enumerate() {
            if self.len >= self.expected_len.unwrap_or(PES_TS_HEADER_MAX_BYTES) {
                break;
            }
            self.bytes[self.len] = byte;
            self.offsets[self.len] = payload_start + index;
            self.len += 1;

            match self.len {
                1 | 2 if byte != 0x00 => return PesHeaderStep::Reject,
                3 if byte != 0x01 => return PesHeaderStep::Reject,
                4 if byte < 0xBC || !pes_stream_id_has_optional_header(byte) => return PesHeaderStep::Reject,
                7 if (byte & 0xC0) != 0x80 => return PesHeaderStep::Reject,
                8 => {
                    let pts_dts_flags = (byte >> 6) & 0b11;
                    if pts_dts_flags != 0b10 && pts_dts_flags != 0b11 {
                        return PesHeaderStep::Reject;
                    }
                }
                9 => {
                    let pts_dts_flags = (self.bytes[7] >> 6) & 0b11;
                    let header_data_length = usize::from(byte);
                    self.expected_len = match pts_dts_flags {
                        0b10 if header_data_length >= 5 => Some(14),
                        0b11 if header_data_length >= 10 => Some(19),
                        _ => return PesHeaderStep::Reject,
                    };
                }
                _ => {}
            }
        }

        if self.expected_len.is_some_and(|expected| self.len >= expected) {
            return self.finish(finish_packet);
        }
        PesHeaderStep::NeedMore
    }

    fn finish(&self, finish_packet: usize) -> PesHeaderStep {
        let pts_dts_flags = (self.bytes[7] >> 6) & 0b11;
        match pts_dts_flags {
            0b10 => {
                let pts_bytes = &self.bytes[9..14];
                if !valid_timestamp(pts_bytes, 0x02) {
                    return PesHeaderStep::Reject;
                }
                let Ok(offsets) = self.offsets[9..14].try_into() else {
                    return PesHeaderStep::Reject;
                };
                PesHeaderStep::Complete(CompletedPes {
                    start_packet: self.start_packet,
                    finish_packet,
                    pts: PesTimestampField { offsets, value: decode_timestamp(pts_bytes), prefix: 0x20 },
                    dts: None,
                })
            }
            0b11 => {
                let pts_bytes = &self.bytes[9..14];
                let dts_bytes = &self.bytes[14..19];
                if !valid_timestamp(pts_bytes, 0x03) || !valid_timestamp(dts_bytes, 0x01) {
                    return PesHeaderStep::Reject;
                }
                let (Ok(pts_offsets), Ok(dts_offsets)) =
                    (self.offsets[9..14].try_into(), self.offsets[14..19].try_into())
                else {
                    return PesHeaderStep::Reject;
                };
                PesHeaderStep::Complete(CompletedPes {
                    start_packet: self.start_packet,
                    finish_packet,
                    pts: PesTimestampField { offsets: pts_offsets, value: decode_timestamp(pts_bytes), prefix: 0x30 },
                    dts: Some(PesTimestampField {
                        offsets: dts_offsets,
                        value: decode_timestamp(dts_bytes),
                        prefix: 0x10,
                    }),
                })
            }
            _ => PesHeaderStep::Reject,
        }
    }
}

#[derive(Default)]
struct PesHeaderTracker {
    open: HashMap<u16, PendingPesHeader>,
}

impl PesHeaderTracker {
    fn clear(&mut self) { self.open.clear(); }

    fn evict_oldest(&mut self) {
        if let Some((&oldest_pid, _)) = self.open.iter().min_by_key(|(_, pending)| pending.start_packet) {
            self.open.remove(&oldest_pid);
        }
    }

    fn observe(&mut self, pid: u16, view: TsPacket<'_>, pkt_idx: usize, pkt_offset: usize) -> Option<CompletedPes> {
        if (view.0[3] & 0xC0) != 0 {
            self.open.remove(&pid);
            return None;
        }
        if view.payload_unit_start() {
            self.open.remove(&pid);
            let payload_offset = view.payload_offset()?;
            let payload = &view.0[payload_offset..];
            if payload[0] != 0x00 {
                return None;
            }
            let mut pending = PendingPesHeader::new(pkt_idx);
            return match pending.append(payload, pkt_offset + payload_offset, pkt_idx) {
                PesHeaderStep::Complete(done) => Some(done),
                PesHeaderStep::Reject => None,
                PesHeaderStep::NeedMore => {
                    if self.open.len() >= MAX_PENDING_PES_PIDS {
                        self.evict_oldest();
                    }
                    self.open.insert(pid, pending);
                    None
                }
            };
        }
        if view.discontinuity() {
            self.open.remove(&pid);
            return None;
        }
        if self.open.is_empty() {
            return None;
        }
        let payload_offset = view.payload_offset()?;
        let mut pending = self.open.remove(&pid)?;
        match pending.append(&view.0[payload_offset..], pkt_offset + payload_offset, pkt_idx) {
            PesHeaderStep::Complete(done) => Some(done),
            PesHeaderStep::Reject => None,
            PesHeaderStep::NeedMore => {
                self.open.insert(pid, pending);
                None
            }
        }
    }
}

fn valid_timestamp(bytes: &[u8], expected_prefix: u8) -> bool {
    bytes.len() >= 5 && bytes[0] >> 4 == expected_prefix && bytes[0] & 1 == 1 && bytes[2] & 1 == 1 && bytes[4] & 1 == 1
}

fn compute_hold_from(open: &HashMap<u16, PendingPesHeader>, completed: &[CompletedPes], total_packets: usize) -> usize {
    let Some(mut hold_from) = open.values().map(|pending| pending.start_packet).min() else {
        return total_packets;
    };
    for item in completed.iter().rev() {
        if item.finish_packet >= hold_from && item.start_packet < hold_from {
            hold_from = item.start_packet;
        }
    }
    hold_from
}

fn scan_chunk_pes(packets: &[u8], programs: &ProgramMap, flush: bool) -> (Vec<CompletedPes>, usize) {
    let total_packets = packets.len() / TS_PACKET_SIZE;
    let mut scan_programs = programs.clone();
    let mut tracker = PesHeaderTracker::default();
    let mut completed = Vec::new();
    for (idx, packet) in packets.as_chunks::<TS_PACKET_SIZE>().0.iter().enumerate() {
        let view = TsPacket(packet);
        scan_programs.observe(view);
        let pid = view.pid();
        if pid == NULL_PID || pid == PAT_PID || scan_programs.is_pmt_pid(pid) {
            continue;
        }
        if let Some(done) = tracker.observe(pid, view, idx, idx * TS_PACKET_SIZE) {
            completed.push(done);
        }
    }
    if flush {
        return (completed, total_packets);
    }
    let mut hold_from = compute_hold_from(&tracker.open, &completed, total_packets);
    while !tracker.open.is_empty() && total_packets.saturating_sub(hold_from) > MAX_SPLIT_PES_HOLD_PACKETS {
        tracker.evict_oldest();
        hold_from = compute_hold_from(&tracker.open, &completed, total_packets);
    }
    completed.retain(|item| item.finish_packet < hold_from);
    (completed, hold_from)
}

fn update_max_ts(slot: &mut Option<u64>, ts: u64) {
    if slot.is_none_or(|prev| forward_clock_distance_90khz(prev, ts) < HALF_PTS_DTS_CYCLE) {
        *slot = Some(ts);
    }
}

/// A change to an emitted packet, applied after the chunk was observed.
enum PacketEdit {
    Discontinuity { offset: usize },
    Version { payload: std::ops::Range<usize>, version: u8 },
    Cc { offset: usize, cc: u8 },
    Pcr { offset: usize, bytes: [u8; 6] },
    Timestamp { offsets: [usize; 5], bytes: [u8; 5] },
}

pub enum SpliceOutput {
    /// Nothing to send yet.
    Hold,
    /// Whole TS packets to send.
    Emit(Bytes),
    /// Whole TS packets in two pieces, sent in order: the packet completed from carried-over
    /// bytes and the aligned rest of the chunk, which is passed on without copying.
    EmitTwo(Bytes, Bytes),
}

impl SpliceOutput {
    fn of(first: Option<Bytes>, second: Option<Bytes>) -> Self {
        match (first.filter(|bytes| !bytes.is_empty()), second.filter(|bytes| !bytes.is_empty())) {
            (Some(first), Some(second)) => Self::EmitTwo(first, second),
            (Some(single), None) | (None, Some(single)) => Self::Emit(single),
            (None, None) => Self::Hold,
        }
    }
}

/// Set of 13-bit PIDs.
struct PidSet(Box<[u64; 128]>);

impl PidSet {
    fn new() -> Self { Self(Box::new([0; 128])) }

    fn clear(&mut self) { self.0.fill(0); }

    /// Adds `pid`; true when it was not in the set.
    fn insert(&mut self, pid: u16) -> bool {
        let (word, bit) = (usize::from(pid >> 6) & 127, 1u64 << (pid & 63));
        let added = self.0[word] & bit == 0;
        self.0[word] |= bit;
        added
    }
}

/// Version rewrite of one member: per table, the offset added to the source version.
#[derive(Default)]
struct VersionOffsets {
    pat: Option<u8>,
    pmt: HashMap<u16, u8>,
}

struct FirstRapState {
    /// Set when the first packet arrives; stays unset for a fresh aligner that has seen no data yet.
    started: Option<Instant>,
    buffer: BytesMut,
    first_pat: Option<usize>,
    last_pat: Option<usize>,
    pmt_after_last_pat: bool,
    /// Video PES whose start packet showed no keyframe yet: the PAT before its start and the
    /// elementary data read so far, searched on as its next packets arrive.
    open_pes: Option<(usize, Vec<u8>)>,
}

impl FirstRapState {
    fn pending() -> Self {
        Self {
            started: None,
            buffer: BytesMut::new(),
            first_pat: None,
            last_pat: None,
            pmt_after_last_pat: false,
            open_pes: None,
        }
    }
}

enum Aligning {
    FirstRap(FirstRapState),
    Trim(TsLiveEdgeTrim),
}

/// Aligns provider bytes to whole TS packets and splices a new member into the output: after
/// `begin_member` the new member is held back until it can start at a PAT/PMT followed by a
/// keyframe, its PSI versions continue the ones already emitted, and the first packet per PID
/// announces the discontinuity.
pub struct TsSpliceAligner {
    carry: BytesMut,
    budget_bytes: usize,
    first_rap_budget: Duration,
    trim_budget: Duration,
    trim_target: Duration,
    programs: ProgramMap,
    aligning: Option<Aligning>,
    /// Number of members started; the first one is never rewritten.
    members: u32,
    offsets: VersionOffsets,
    emitted_pat_version: Option<u8>,
    emitted_pmt_versions: HashMap<u16, u8>,
    discontinuity_seen: PidSet,
    buffer: Duration,
    last_update: Option<Instant>,
    emitted_clock: PcrClock,
    new_member_pending: bool,
    last_cc: Box<[Option<u8>; 8192]>,
    pcr_discontinuity_pending: bool,
    last_emitted_pcr_27mhz: Option<u64>,
    max_emitted_ts_90khz: Option<u64>,
    rebase: RebaseState,
    pes_hold: BytesMut,
    first_member_pes: PesHeaderTracker,
}

impl TsSpliceAligner {
    /// Creates an aligner for a fresh stream start. With a non-zero trim target the first member
    /// starts at its first RAP without a hold; the target applies to members started later with
    /// `begin_member`. With a zero target the first member passes through at once.
    #[must_use]
    pub fn new(budget_bytes: usize, first_rap_budget: Duration, trim_budget: Duration, trim_target: Duration) -> Self {
        let aligning = (!trim_target.is_zero()).then(|| Aligning::FirstRap(FirstRapState::pending()));
        Self {
            carry: BytesMut::new(),
            budget_bytes,
            first_rap_budget,
            trim_budget,
            trim_target,
            programs: ProgramMap::default(),
            aligning,
            members: 1,
            offsets: VersionOffsets::default(),
            emitted_pat_version: None,
            emitted_pmt_versions: HashMap::new(),
            discontinuity_seen: PidSet::new(),
            buffer: Duration::ZERO,
            last_update: None,
            emitted_clock: PcrClock::new(),
            new_member_pending: false,
            last_cc: Box::new([None; 8192]),
            pcr_discontinuity_pending: false,
            last_emitted_pcr_27mhz: None,
            max_emitted_ts_90khz: None,
            rebase: RebaseState::None,
            pes_hold: BytesMut::new(),
            first_member_pes: PesHeaderTracker::default(),
        }
    }

    /// Drains the estimated player buffer to `now` and returns the remaining duration.
    pub fn buffer_at(&mut self, now: Instant) -> Duration {
        if let Some(last) = self.last_update {
            let wall_delta = now.saturating_duration_since(last);
            self.buffer = self.buffer.saturating_sub(wall_delta);
        }
        self.last_update = Some(now);
        self.buffer
    }

    /// Wall-clock deadline for the running hold, or `None` if not aligning or hold has not started.
    #[must_use]
    pub fn hold_deadline(&self, now: Instant) -> Option<Instant> {
        match &self.aligning {
            Some(Aligning::FirstRap(state)) => state.started.map(|started| started + self.first_rap_budget),
            Some(Aligning::Trim(trim)) => trim.next_wake(now),
            None => None,
        }
    }

    /// Re-evaluates a running hold: returns held bytes if ready to emit, or `None`.
    pub fn poll_hold(&mut self, now: Instant) -> Option<Bytes> {
        // The same path as a packet push, so a first-RAP hold over its budget starts at the first PAT or, without
        // one, at the first packet. `finish_at` (member end) keeps dropping a member that never sent a PAT.
        self.push_aligning(Bytes::new(), now).filter(|bytes| !bytes.is_empty())
    }

    /// Starts the next member: its bytes are held until the splice point.
    pub fn begin_member(&mut self, now: Instant) {
        self.carry.clear();
        self.pes_hold.clear();
        self.first_member_pes.clear();
        self.programs.reset();
        self.offsets = VersionOffsets::default();
        self.discontinuity_seen.clear();
        self.pcr_discontinuity_pending = true;
        self.rebase = if self.last_emitted_pcr_27mhz.is_some() || self.max_emitted_ts_90khz.is_some() {
            RebaseState::Pending {
                prev_pcr_27mhz: self.last_emitted_pcr_27mhz,
                prev_max_ts_90khz: self.max_emitted_ts_90khz,
            }
        } else {
            RebaseState::None
        };
        self.members += 1;
        self.new_member_pending = true;
        let buffered = self.buffer_at(now);
        self.aligning = Some(if self.trim_target.is_zero() {
            Aligning::FirstRap(FirstRapState::pending())
        } else {
            let mut trim = TsLiveEdgeTrim::new(self.trim_target, self.trim_budget, self.budget_bytes);
            trim.set_player_buffer(buffered, now);
            Aligning::Trim(trim)
        });
    }

    #[must_use]
    pub fn is_aligning(&self) -> bool { self.aligning.is_some() }

    /// Ends a running hold: returns the held bytes from the best start point, or `None` if nothing is held.
    /// After this call aligning is finished and future packets pass through.
    pub fn finish(&mut self) -> Option<Bytes> { self.finish_at(Instant::now()) }

    /// Holds the first member until its first RAP. No-op when the first member already aligns.
    pub fn begin_first_rap(&mut self) {
        if self.aligning.is_none() {
            self.aligning = Some(Aligning::FirstRap(FirstRapState::pending()));
        }
    }

    /// Ends a running hold at `now`: returns the held bytes from the best start point, or `None` if nothing is held.
    /// After this call aligning is finished and future packets pass through.
    pub fn finish_at(&mut self, now: Instant) -> Option<Bytes> {
        let Some(aligning) = self.aligning.take() else {
            return self.flush_pes_hold(now);
        };
        let output = match aligning {
            Aligning::Trim(mut trim) => trim.finish_at(now)?,
            Aligning::FirstRap(mut state) => {
                let start = state.first_pat?.min(state.buffer.len());
                let mut buffer = std::mem::take(&mut state.buffer);
                if buffer.is_empty() {
                    return None;
                }
                buffer.advance(start);
                buffer.freeze()
            }
        };
        if output.is_empty() {
            return None;
        }
        self.complete_aligning(output, now, true)
    }

    /// Ends a first-RAP hold at `now`, emitting held packets from the first PAT, or from the
    /// first packet when no PAT arrived. Unlike `finish_at`, a member without a PAT keeps its bytes.
    pub fn finish_first_rap_at(&mut self, now: Instant) -> Option<Bytes> {
        let Some(aligning) = self.aligning.take() else {
            return self.flush_pes_hold(now);
        };
        let output = match aligning {
            Aligning::Trim(mut trim) => trim.finish_at(now)?,
            Aligning::FirstRap(mut state) => {
                if state.buffer.is_empty() {
                    return None;
                }
                let start = state.first_pat.unwrap_or(0).min(state.buffer.len());
                let mut buffer = std::mem::take(&mut state.buffer);
                buffer.advance(start);
                buffer.freeze()
            }
        };
        if output.is_empty() {
            return None;
        }
        self.complete_aligning(output, now, true)
    }

    /// Flushes packets held after alignment for an incomplete split PES header without ending an
    /// active pre-splice alignment hold.
    pub fn flush_pes_hold(&mut self, now: Instant) -> Option<Bytes> {
        if self.aligning.is_some() || self.pes_hold.is_empty() {
            return None;
        }
        self.process_emitted(Bytes::new(), now, true)
    }

    /// Number of post-alignment bytes currently held waiting for a split PES header.
    #[must_use]
    pub fn pes_hold_len(&self) -> usize { self.pes_hold.len() }

    pub fn push(&mut self, chunk: Bytes, now: Instant) -> SpliceOutput {
        let (head, body) = self.whole_packets(chunk);
        let head = head.and_then(|head| self.emit_packets(head, now));
        let body = self.emit_packets(body, now);
        SpliceOutput::of(head, body)
    }

    fn emit_packets(&mut self, packets: Bytes, now: Instant) -> Option<Bytes> {
        if self.aligning.is_some() {
            return self.push_aligning(packets, now);
        }
        (!packets.is_empty()).then(|| self.process_emitted(packets, now, false)).flatten()
    }

    /// Whole packets of `chunk` plus what was carried over: the packet completed from the carry
    /// (copied, at most 187 bytes from the chunk) and the aligned rest of the chunk (not copied).
    fn whole_packets(&mut self, mut chunk: Bytes) -> (Option<Bytes>, Bytes) {
        let mut head = None;
        if !self.carry.is_empty() {
            if self.carry[0] != TS_SYNC_BYTE {
                return (None, self.resync(&chunk));
            }
            let need = TS_PACKET_SIZE - self.carry.len();
            if chunk.len() < need {
                self.carry.extend_from_slice(&chunk);
                return (None, Bytes::new());
            }
            self.carry.extend_from_slice(&chunk[..need]);
            chunk.advance(need);
            head = Some(self.carry.split().freeze());
        }
        if chunk.first().is_some_and(|byte| *byte != TS_SYNC_BYTE) {
            return (head, self.resync(&chunk));
        }
        let whole = chunk.len() / TS_PACKET_SIZE * TS_PACKET_SIZE;
        self.carry.extend_from_slice(&chunk[whole..]);
        chunk.truncate(whole);
        (head, chunk)
    }

    /// Copying path for input without packet sync at its start: finds the sync and returns the
    /// whole packets after it.
    fn resync(&mut self, chunk: &[u8]) -> Bytes {
        self.carry.extend_from_slice(chunk);
        if self.carry.first() != Some(&TS_SYNC_BYTE) {
            let Some(offset) = ts_sync_offset(&self.carry) else {
                let keep = self.carry.len().min(TS_PACKET_SIZE - 1);
                let drop = self.carry.len() - keep;
                self.carry.advance(drop);
                return Bytes::new();
            };
            self.carry.advance(offset);
        }
        let whole = self.carry.len() / TS_PACKET_SIZE * TS_PACKET_SIZE;
        self.carry.split_to(whole).freeze()
    }

    fn push_aligning(&mut self, packets: Bytes, now: Instant) -> Option<Bytes> {
        let mut aligning = self.aligning.take()?;
        let output = match &mut aligning {
            Aligning::FirstRap(state) => {
                if !packets.is_empty() {
                    state.started.get_or_insert(now);
                }
                let Some(started) = state.started else {
                    self.aligning = Some(aligning);
                    return None;
                };
                let mut start = None;
                for packet in packets.as_chunks::<TS_PACKET_SIZE>().0 {
                    let position = state.buffer.len();
                    state.buffer.extend_from_slice(packet);
                    if start.is_some() {
                        continue;
                    }
                    let view = TsPacket(packet);
                    if view.pid() == PAT_PID && view.payload_unit_start() {
                        state.first_pat.get_or_insert(position);
                        state.last_pat = Some(position);
                        state.pmt_after_last_pat = false;
                    }
                    if self.programs.observe(view) && state.last_pat.is_some() {
                        if self.programs.video().is_none() {
                            state.pmt_after_last_pat = true;
                            start = state.last_pat;
                            continue;
                        }
                        if self.programs.video_pmt() == Some(view.pid()) {
                            state.pmt_after_last_pat = true;
                        }
                    }
                    if !state.pmt_after_last_pat {
                        // New PES starts stay gated; continuations of an open PES keep scanning.
                        if view.payload_unit_start() {
                            if self.programs.video().is_some_and(|(pid, _)| pid == view.pid()) {
                                state.open_pes = None;
                            }
                        } else if let Some(pat) = self.continue_open_pes(state, view) {
                            start = Some(pat);
                        }
                        continue;
                    }
                    if self.is_keyframe(view) {
                        start = state.last_pat;
                    } else if let Some(pat) = self.continue_open_pes(state, view) {
                        start = Some(pat);
                    }
                }
                let over_budget = state.buffer.len() > self.budget_bytes
                    || now.saturating_duration_since(started) >= self.first_rap_budget;
                let start = match start {
                    Some(start) => start,
                    None if over_budget => state.first_pat.unwrap_or(0),
                    None => {
                        self.aligning = Some(aligning);
                        return None;
                    }
                };
                // Dropping the skipped head keeps the buffer the only owner, so the PSI rewrite below
                // edits it in place instead of copying it.
                let mut buffer = std::mem::take(&mut state.buffer);
                buffer.advance(start);
                buffer.freeze()
            }
            Aligning::Trim(trim) => match trim.push(packets, now) {
                TrimOutput::Hold => {
                    self.aligning = Some(aligning);
                    return None;
                }
                TrimOutput::Emit(output) => output,
            },
        };
        self.complete_aligning(output, now, false)
    }

    fn complete_aligning(&mut self, output: Bytes, now: Instant, flush: bool) -> Option<Bytes> {
        // The emitted part is observed again from its start on for versions and discontinuity.
        self.programs.reset();
        self.process_emitted(output, now, flush)
    }

    /// Follows the elementary data of a video PES across its packets; returns the PAT before the
    /// PES start once a keyframe shows up within its first bytes.
    fn continue_open_pes(&self, state: &mut FirstRapState, view: TsPacket<'_>) -> Option<usize> {
        let (pid, stream_type) = self.programs.video()?;
        if view.pid() != pid {
            return None;
        }
        if view.payload_unit_start() {
            // A new PES without keyframe in its start packet: its next packets may hold it.
            state.open_pes = state.last_pat.zip(pes_elementary_data(view.payload()).map(<[u8]>::to_vec));
            return None;
        }
        let (pat, data) = state.open_pes.as_mut()?;
        let room = KEYFRAME_SCAN_BYTES.saturating_sub(data.len());
        let payload = view.payload();
        data.extend_from_slice(&payload[..payload.len().min(room)]);
        if es_has_keyframe(stream_type, data) {
            let pat = *pat;
            state.open_pes = None;
            return Some(pat);
        }
        if data.len() >= KEYFRAME_SCAN_BYTES {
            state.open_pes = None;
        }
        None
    }

    fn is_keyframe(&self, view: TsPacket<'_>) -> bool {
        let Some((pid, stream_type)) = self.programs.video() else {
            return false;
        };
        view.pid() == pid
            && view.payload_unit_start()
            && (view.random_access() || is_idr_start(stream_type, view.payload()))
    }

    fn observe_emitted_clock(&mut self, view: TsPacket<'_>) -> Duration {
        match self.emitted_clock.observe(view) {
            PcrProgress::Advance { delta, .. } => delta,
            PcrProgress::None | PcrProgress::First { .. } | PcrProgress::Discontinuity { .. } => Duration::ZERO,
        }
    }

    fn record_pes_frontier(&mut self, done: &CompletedPes) {
        update_max_ts(&mut self.max_emitted_ts_90khz, done.pts.value);
        if let Some(dts) = done.dts {
            update_max_ts(&mut self.max_emitted_ts_90khz, dts.value);
        }
    }

    fn process_first_member(&mut self, packets: &Bytes) -> Duration {
        let mut media_delta = Duration::ZERO;
        for packet in packets.as_chunks::<TS_PACKET_SIZE>().0 {
            let view = TsPacket(packet);
            media_delta = media_delta.saturating_add(self.observe_emitted_clock(view));
            self.programs.observe(view);
            let _ = self.emitted_version(view, false);
            let pid = view.pid();
            if pid == NULL_PID {
                continue;
            }
            if view.has_payload() {
                self.last_cc[usize::from(pid)] = Some(packet[3] & 0x0F);
            } else {
                self.last_cc[usize::from(pid)].get_or_insert(packet[3] & 0x0F);
            }
            if pid != PAT_PID && !self.programs.is_pmt_pid(pid) {
                if let Some(pcr) = extract_valid_pcr(view) {
                    self.last_emitted_pcr_27mhz = Some(pcr);
                }
                if let Some(done) = self.first_member_pes.observe(pid, view, 0, 0) {
                    self.record_pes_frontier(&done);
                }
            }
        }
        media_delta
    }

    fn take_ready_packets(&mut self, packets: Bytes, flush: bool) -> Option<(Bytes, Vec<CompletedPes>)> {
        if self.pes_hold.is_empty() {
            if packets.is_empty() {
                return None;
            }
            let (completed, hold_from) = scan_chunk_pes(&packets, &self.programs, flush);
            let total_packets = packets.len() / TS_PACKET_SIZE;
            if hold_from == 0 {
                self.pes_hold.extend_from_slice(&packets);
                return None;
            }
            if hold_from == total_packets {
                return Some((packets, completed));
            }
            let split_at = hold_from * TS_PACKET_SIZE;
            self.pes_hold.extend_from_slice(&packets[split_at..]);
            return Some((packets.slice(..split_at), completed));
        }
        self.pes_hold.extend_from_slice(&packets);
        let (completed, hold_from) = scan_chunk_pes(&self.pes_hold, &self.programs, flush);
        if hold_from == 0 {
            return None;
        }
        let split_at = hold_from * TS_PACKET_SIZE;
        Some((self.pes_hold.split_to(split_at).freeze(), completed))
    }

    fn apply_completed_pes(&mut self, done: &CompletedPes, edits: &mut Vec<PacketEdit>) {
        match self.rebase {
            RebaseState::Active { offset_90khz, .. } => {
                for field in std::iter::once(done.pts).chain(done.dts) {
                    let new_ts = add_pts_dts_offset(field.value, offset_90khz);
                    if offset_90khz != 0 {
                        let mut bytes = encode_timestamp(new_ts);
                        bytes[0] = (bytes[0] & 0x0F) | field.prefix;
                        edits.push(PacketEdit::Timestamp { offsets: field.offsets, bytes });
                    }
                    update_max_ts(&mut self.max_emitted_ts_90khz, new_ts);
                }
            }
            RebaseState::None | RebaseState::Pending { .. } => self.record_pes_frontier(done),
        }
    }

    /// Locks the member's uniform clock offset from the first emitted chunk carrying a valid PCR
    /// or PES timestamp (best-effort without adding a post-align hold if the other clock kind
    /// arrives in a later chunk).
    fn resolve_pending_rebase(&mut self, packets: &Bytes, completed_pes: &[CompletedPes]) {
        let RebaseState::Pending { prev_pcr_27mhz, prev_max_ts_90khz } = self.rebase else {
            return;
        };
        let mut local_programs = ProgramMap::new();
        let mut first_new_pcr_90khz: Option<u64> = None;
        for packet in packets.as_chunks::<TS_PACKET_SIZE>().0 {
            let view = TsPacket(packet);
            local_programs.observe(view);
            let pid = view.pid();
            if pid == NULL_PID || pid == PAT_PID || self.programs.is_pmt_pid(pid) || local_programs.is_pmt_pid(pid) {
                continue;
            }
            if let Some(pcr) = extract_valid_pcr(view) {
                first_new_pcr_90khz = Some(pcr / 300);
                break;
            }
        }
        let mut min_new_ts_90khz: Option<u64> = None;
        for done in completed_pes {
            for candidate in std::iter::once(done.pts.value).chain(done.dts.map(|dts| dts.value)) {
                match min_new_ts_90khz {
                    None => min_new_ts_90khz = Some(candidate),
                    Some(cur) if forward_clock_distance_90khz(candidate, cur) < HALF_PTS_DTS_CYCLE => {
                        min_new_ts_90khz = Some(candidate);
                    }
                    _ => {}
                }
            }
        }
        if first_new_pcr_90khz.is_none() && min_new_ts_90khz.is_none() {
            return;
        }
        let delta_pcr = match (prev_pcr_27mhz, first_new_pcr_90khz) {
            (Some(prev), Some(new)) => {
                let prev_ceil = pcr_27mhz_ceil_90khz(prev);
                Some(forward_clock_distance_90khz(new, add_pts_dts_offset(prev_ceil, MIN_SPLICE_CLOCK_GAP_90KHZ)))
            }
            _ => None,
        };
        let delta_ts = match (prev_max_ts_90khz, min_new_ts_90khz) {
            (Some(prev), Some(new)) => {
                Some(forward_clock_distance_90khz(new, add_pts_dts_offset(prev, MIN_SPLICE_CLOCK_GAP_90KHZ)))
            }
            _ => None,
        };
        let offset_90khz = match (delta_pcr, delta_ts) {
            (Some(d_pcr), Some(d_ts)) => {
                if forward_clock_distance_90khz(d_pcr, d_ts) < HALF_PTS_DTS_CYCLE {
                    d_ts
                } else {
                    d_pcr
                }
            }
            (Some(d), None) | (None, Some(d)) => d,
            (None, None) => match (prev_pcr_27mhz, min_new_ts_90khz, prev_max_ts_90khz, first_new_pcr_90khz) {
                (Some(prev_pcr), Some(new_ts), _, _) => {
                    let prev_ceil = pcr_27mhz_ceil_90khz(prev_pcr);
                    forward_clock_distance_90khz(new_ts, add_pts_dts_offset(prev_ceil, MIN_SPLICE_CLOCK_GAP_90KHZ))
                }
                (_, _, Some(prev_ts), Some(new_pcr)) => {
                    forward_clock_distance_90khz(new_pcr, add_pts_dts_offset(prev_ts, MIN_SPLICE_CLOCK_GAP_90KHZ))
                }
                _ => 0,
            },
        };
        self.rebase = RebaseState::Active { offset_90khz, offset_27mhz: pcr_offset_27mhz(offset_90khz) };
    }

    fn apply_edits(packets: Bytes, edits: Vec<PacketEdit>, prepend_markers: &[usize]) -> Bytes {
        // In place when the chunk is ours alone, a copy only when it is shared.
        let mut buffer = packets.try_into_mut().unwrap_or_else(|shared| BytesMut::from(&shared[..]));
        for edit in edits {
            match edit {
                PacketEdit::Discontinuity { offset } => buffer[offset + 5] |= 0x80,
                PacketEdit::Cc { offset, cc } => buffer[offset + 3] = (buffer[offset + 3] & 0xF0) | cc,
                PacketEdit::Pcr { offset, bytes } => buffer[offset..offset + 6].copy_from_slice(&bytes),
                PacketEdit::Timestamp { offsets, bytes } => {
                    for (pos, byte) in offsets.into_iter().zip(bytes) {
                        buffer[pos] = byte;
                    }
                }
                PacketEdit::Version { payload, version } => {
                    let payload = &mut buffer[payload];
                    if let Some(range) = single_packet_section(payload) {
                        rewrite_section_version(&mut payload[range], version);
                    }
                }
            }
        }
        if prepend_markers.is_empty() {
            return buffer.freeze();
        }
        let mut out = BytesMut::with_capacity(buffer.len() + prepend_markers.len() * TS_PACKET_SIZE);
        let mut marker_iter = prepend_markers.iter().copied().peekable();
        for (index, edited_packet) in buffer.as_chunks::<TS_PACKET_SIZE>().0.iter().enumerate() {
            if marker_iter.peek() == Some(&index) {
                marker_iter.next();
                append_finite_discontinuity_packet(edited_packet, &mut out);
            }
            out.extend_from_slice(edited_packet);
        }
        out.freeze()
    }

    /// Observes packets about to be emitted and applies the version rewrite and discontinuity
    /// flags of a member after the first. Copies only when a packet changes.
    fn process_emitted(&mut self, packets: Bytes, now: Instant, flush: bool) -> Option<Bytes> {
        let rewrite = self.members > 1;
        if !rewrite {
            if self.new_member_pending {
                self.new_member_pending = false;
                self.emitted_clock.begin_member();
            }
            self.buffer_at(now);
            let media_delta = self.process_first_member(&packets);
            self.buffer = self.buffer.saturating_add(media_delta);
            return (!packets.is_empty()).then_some(packets);
        }

        let (emit_packets, completed_pes) = self.take_ready_packets(packets, flush)?;
        if self.new_member_pending {
            self.new_member_pending = false;
            self.emitted_clock.begin_member();
        }
        self.buffer_at(now);
        self.resolve_pending_rebase(&emit_packets, &completed_pes);

        let mut media_delta = Duration::ZERO;
        let mut edits: Vec<PacketEdit> = Vec::new();
        let mut prepend_markers: Vec<usize> = Vec::new();
        let mut completed_iter = completed_pes.iter().peekable();

        for (index, packet) in emit_packets.as_chunks::<TS_PACKET_SIZE>().0.iter().enumerate() {
            let view = TsPacket(packet);
            media_delta = media_delta.saturating_add(self.observe_emitted_clock(view));
            self.programs.observe(view);
            let offset = index * TS_PACKET_SIZE;
            let pid = view.pid();
            let is_psi = pid == PAT_PID || self.programs.is_pmt_pid(pid);

            if pid != NULL_PID {
                let incoming_cc = packet[3] & 0x0F;
                let next_cc = if view.has_payload() {
                    let next = self.last_cc[usize::from(pid)].map_or(incoming_cc, |prev| (prev + 1) & 0x0F);
                    self.last_cc[usize::from(pid)] = Some(next);
                    next
                } else {
                    let next = self.last_cc[usize::from(pid)].unwrap_or(incoming_cc);
                    self.last_cc[usize::from(pid)].get_or_insert(next);
                    next
                };
                if next_cc != incoming_cc {
                    edits.push(PacketEdit::Cc { offset, cc: next_cc });
                }
            }

            if pid != NULL_PID && !is_psi {
                let valid_pcr = extract_valid_pcr(view);
                if self.discontinuity_seen.insert(pid) {
                    if view.adaptation_len().is_some_and(|len| len >= 1) {
                        edits.push(PacketEdit::Discontinuity { offset });
                        if valid_pcr.is_some() {
                            self.pcr_discontinuity_pending = false;
                        }
                    } else {
                        prepend_markers.push(index);
                    }
                } else if self.pcr_discontinuity_pending && valid_pcr.is_some() {
                    edits.push(PacketEdit::Discontinuity { offset });
                    self.pcr_discontinuity_pending = false;
                }

                if let Some(pcr) = valid_pcr {
                    match self.rebase {
                        RebaseState::Active { offset_27mhz, .. } => {
                            let new_pcr = add_pcr_offset_27mhz(pcr, offset_27mhz);
                            if offset_27mhz != 0 {
                                edits.push(PacketEdit::Pcr { offset: offset + 6, bytes: encode_pcr(new_pcr) });
                            }
                            self.last_emitted_pcr_27mhz = Some(new_pcr);
                        }
                        RebaseState::None | RebaseState::Pending { .. } => self.last_emitted_pcr_27mhz = Some(pcr),
                    }
                }

                while let Some(done) = completed_iter.next_if(|done| done.finish_packet == index) {
                    self.apply_completed_pes(done, &mut edits);
                }
            }

            if let Some(version) = self.emitted_version(view, true) {
                if let Some(payload_offset) = view.payload_offset() {
                    edits.push(PacketEdit::Version {
                        payload: offset + payload_offset..offset + TS_PACKET_SIZE,
                        version,
                    });
                }
            }
        }
        self.buffer = self.buffer.saturating_add(media_delta);

        Some(if prepend_markers.is_empty() && edits.is_empty() {
            emit_packets
        } else {
            Self::apply_edits(emit_packets, edits, &prepend_markers)
        })
    }

    /// Records the version a PSI section in `view` is emitted with; returns it when it differs from
    /// the source version and the packet has to be rewritten.
    fn emitted_version(&mut self, view: TsPacket<'_>, rewrite: bool) -> Option<u8> {
        if !view.payload_unit_start() {
            return None;
        }
        let pid = view.pid();
        let program = if pid == PAT_PID { None } else { Some(self.programs.program_of_pmt(pid)?) };
        let payload = view.payload();
        let range = single_packet_section(payload)?;
        let section = &payload[range];
        let expected_table = if program.is_some() { PMT_TABLE_ID } else { PAT_TABLE_ID };
        if section[0] != expected_table {
            return None;
        }
        let source = section_version(section);
        let (offset, last_emitted) = match program {
            None => (&mut self.offsets.pat, &mut self.emitted_pat_version),
            Some(program) => {
                let last = self.emitted_pmt_versions.get(&program).copied();
                let offset = self.offsets.pmt.entry(program).or_insert_with(|| {
                    if rewrite {
                        last.map_or(0, |last| (last + 1 + 32 - source) % 32)
                    } else {
                        0
                    }
                });
                let version = (source + *offset) % 32;
                self.emitted_pmt_versions.insert(program, version);
                return (version != source).then_some(version);
            }
        };
        let offset = *offset.get_or_insert_with(|| {
            if rewrite {
                last_emitted.map_or(0, |last| (last + 1 + 32 - source) % 32)
            } else {
                0
            }
        });
        let version = (source + offset) % 32;
        *last_emitted = Some(version);
        (version != source).then_some(version)
    }
}
