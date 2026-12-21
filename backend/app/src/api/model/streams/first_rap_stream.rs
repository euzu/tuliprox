use crate::api::model::StreamError;
use bytes::{Bytes, BytesMut};
use futures::Stream;
use std::{
    collections::VecDeque,
    future::Future,
    pin::Pin,
    task::{Context, Poll},
    time::Duration,
};
use tuliprox_mpegts::{
    packet::{TS_PACKET_SIZE, TS_SYNC_BYTE},
    splice::{SpliceOutput, TsSpliceAligner},
};

/// Budget for waiting for the first random access point of a fresh start, on the Tokio clock.
pub const START_BUDGET: Duration = Duration::from_secs(5);

/// Maximum bytes buffered while waiting for the first random access point.
pub const START_MAX_BYTES: usize = 32 * 1024 * 1024;

/// Maximum bytes to probe for an MPEG-TS sync byte before treating the input stream as non-TS.
pub const SYNC_PROBE_BYTES: usize = 8 * TS_PACKET_SIZE;

/// Stream adapter that holds a fresh MPEG-TS stream only until its first random access point
/// (PAT/PMT followed by a video keyframe) is complete, then emits from that point.
/// Non-TS input passes through byte-identical after the sync probe. After the first emit the
/// inner stream passes through directly without buffering.
pub struct FirstRapStream<S> {
    inner: S,
    state: State,
}

enum State {
    Holding(Box<HoldingState>),
    Drain { chunks: VecDeque<Bytes>, then: After },
    PassThrough,
    Ended,
    Error(StreamError),
}

enum After {
    PassThrough,
    End,
    Error(StreamError),
}

struct HoldingState {
    aligner: TsSpliceAligner,
    carry: BytesMut,
    deadline_sleep: Option<Pin<Box<tokio::time::Sleep>>>,
    synced: bool,
}

impl HoldingState {
    fn new() -> Self {
        // A non-zero trim target makes the aligner start its first member at the first RAP.
        // The target value applies only to later members, which never occur on this path.
        let aligner = TsSpliceAligner::new(START_MAX_BYTES, START_BUDGET, START_BUDGET, Duration::from_secs(1));
        Self { aligner, carry: BytesMut::with_capacity(SYNC_PROBE_BYTES), deadline_sleep: None, synced: false }
    }

    /// Arms the budget sleep at the first non-empty chunk, so a stalled short start ends at the budget.
    fn arm_budget(&mut self) {
        if self.deadline_sleep.is_none() {
            let deadline = tokio::time::Instant::now() + START_BUDGET;
            self.deadline_sleep = Some(Box::pin(tokio::time::sleep_until(deadline)));
        }
    }
}

/// Stream start instants follow the Tokio clock, so aligner budgets and sleeps share one domain.
fn clock_now() -> std::time::Instant { tokio::time::Instant::now().into_std() }

fn confirmed_ts_sync_offset(buf: &[u8]) -> Option<usize> {
    let limit = buf.len().min(SYNC_PROBE_BYTES);
    let max_offset = limit.saturating_sub(TS_PACKET_SIZE);
    (0..max_offset).find(|&offset| {
        buf.get(offset) == Some(&TS_SYNC_BYTE) && buf.get(offset + TS_PACKET_SIZE) == Some(&TS_SYNC_BYTE)
    })
}

impl<S> FirstRapStream<S> {
    pub fn new(inner: S) -> Self { Self { inner, state: State::Holding(Box::new(HoldingState::new())) } }

    /// Returns `true` if the stream is still waiting for the first random access point.
    #[must_use]
    #[cfg(test)]
    pub fn is_holding(&self) -> bool { matches!(self.state, State::Holding(_)) }

    fn begin_drain(&mut self, chunks: VecDeque<Bytes>, then: After) {
        if chunks.is_empty() {
            self.state = match then {
                After::PassThrough => State::PassThrough,
                After::End => State::Ended,
                After::Error(err) => State::Error(err),
            };
        } else {
            self.state = State::Drain { chunks, then };
        }
    }

    /// Ends the hold with the aligner's held bytes (from its first PAT, or its first packet without
    /// one) plus the unaligned tail that follows them. Input that never confirmed TS sync passes
    /// through byte-identical from the carry.
    fn finish_hold(&mut self, then: After) {
        let State::Holding(mut holding) = std::mem::replace(&mut self.state, State::Ended) else {
            return;
        };
        let now = clock_now();
        let mut chunks = VecDeque::new();
        if holding.synced {
            if let Some(emitted) = holding.aligner.finish_first_rap_at(now).filter(|bytes| !bytes.is_empty()) {
                chunks.push_back(emitted);
            }
        }
        if !holding.carry.is_empty() {
            chunks.push_back(holding.carry.split().freeze());
        }
        self.begin_drain(chunks, then);
    }

    /// Ends the hold with already emitted pieces plus the unaligned tail that follows them.
    fn finish_emitted(&mut self, pieces: VecDeque<Bytes>, then: After) {
        let State::Holding(mut holding) = std::mem::replace(&mut self.state, State::Ended) else {
            return;
        };
        let mut chunks = pieces;
        if !holding.carry.is_empty() {
            chunks.push_back(holding.carry.split().freeze());
        }
        self.begin_drain(chunks, then);
    }
}

impl<S> Stream for FirstRapStream<S>
where
    S: Stream<Item = Result<Bytes, StreamError>> + Unpin + Send,
{
    type Item = Result<Bytes, StreamError>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let this = &mut *self;
        loop {
            match &mut this.state {
                State::PassThrough => return Pin::new(&mut this.inner).poll_next(cx),
                State::Ended => return Poll::Ready(None),
                State::Error(_) => {
                    let State::Error(err) = std::mem::replace(&mut this.state, State::Ended) else {
                        return Poll::Ready(None);
                    };
                    return Poll::Ready(Some(Err(err)));
                }
                State::Drain { chunks, then } => {
                    let Some(chunk) = chunks.pop_front() else {
                        let then = std::mem::replace(then, After::End);
                        this.state = match then {
                            After::PassThrough => State::PassThrough,
                            After::End => State::Ended,
                            After::Error(err) => State::Error(err),
                        };
                        continue;
                    };
                    if chunks.is_empty() {
                        let then = std::mem::replace(then, After::End);
                        this.state = match then {
                            After::PassThrough => State::PassThrough,
                            After::End => State::Ended,
                            After::Error(err) => State::Error(err),
                        };
                    }
                    return Poll::Ready(Some(Ok(chunk)));
                }
                State::Holding(holding) => {
                    let now = clock_now();

                    if let Some(sleep) = &mut holding.deadline_sleep {
                        if sleep.as_mut().poll(cx).is_ready() {
                            this.finish_hold(After::PassThrough);
                            continue;
                        }
                    }

                    match Pin::new(&mut this.inner).poll_next(cx) {
                        Poll::Pending => return Poll::Pending,
                        Poll::Ready(None) => {
                            this.finish_hold(After::End);
                        }
                        Poll::Ready(Some(Err(err))) => {
                            this.finish_hold(After::Error(err));
                        }
                        Poll::Ready(Some(Ok(chunk))) => {
                            if chunk.is_empty() {
                                continue;
                            }
                            holding.arm_budget();

                            holding.carry.extend_from_slice(&chunk);
                            if !holding.synced {
                                match confirmed_ts_sync_offset(&holding.carry) {
                                    Some(offset) => {
                                        holding.synced = true;
                                        let _ = holding.carry.split_to(offset);
                                    }
                                    None if holding.carry.len() >= SYNC_PROBE_BYTES => {
                                        let non_ts = holding.carry.split().freeze();
                                        this.begin_drain(VecDeque::from([non_ts]), After::PassThrough);
                                        continue;
                                    }
                                    None => continue,
                                }
                            }

                            let whole = (holding.carry.len() / TS_PACKET_SIZE) * TS_PACKET_SIZE;
                            if whole == 0 {
                                continue;
                            }
                            let packets = holding.carry.split_to(whole).freeze();

                            match holding.aligner.push(packets, now) {
                                SpliceOutput::Hold => {}
                                SpliceOutput::Emit(emitted) => {
                                    this.finish_emitted(VecDeque::from([emitted]), After::PassThrough);
                                }
                                SpliceOutput::EmitTwo(first, second) => {
                                    this.finish_emitted(VecDeque::from([first, second]), After::PassThrough);
                                }
                            }
                        }
                    }
                }
            }
        }
    }
}

#[cfg(test)]
#[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss, clippy::uninlined_format_args)]
mod tests {
    use super::*;
    use futures::StreamExt;

    fn mpeg2_crc32(data: &[u8]) -> u32 {
        let mut crc = 0xFFFF_FFFF_u32;
        for &byte in data {
            crc ^= u32::from(byte) << 24;
            for _ in 0..8 {
                crc = if crc & 0x8000_0000 == 0 { crc << 1 } else { (crc << 1) ^ 0x04C1_1DB7 };
            }
        }
        crc
    }

    fn finish_section(mut section: Vec<u8>) -> Vec<u8> {
        let length = section.len() - 3 + 4;
        section[1] = 0xB0 | ((length >> 8) as u8 & 0x0F);
        section[2] = length as u8;
        let crc = mpeg2_crc32(&section);
        section.extend_from_slice(&crc.to_be_bytes());
        section
    }

    fn ts_packet(pid: u16, pusi: bool, af_flags: Option<u8>, payload: &[u8]) -> Vec<u8> {
        let mut packet = vec![0x47, (if pusi { 0x40 } else { 0 }) | ((pid >> 8) as u8 & 0x1F), pid as u8];
        if let Some(flags) = af_flags {
            let af_len = 184 - 1 - payload.len();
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
        packet
    }

    fn pat_packet(version: u8) -> Vec<u8> {
        let pmt_pid: u16 = 0x1000;
        let program: u16 = 1;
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
        let finished = finish_section(section);
        let mut payload = vec![0x00];
        payload.extend_from_slice(&finished);
        ts_packet(0, true, None, &payload)
    }

    fn pmt_packet(version: u8) -> Vec<u8> {
        let pmt_pid: u16 = 0x1000;
        let pcr_pid: u16 = 0x100;
        let program: u16 = 1;
        let mut section = vec![
            0x02,
            0,
            0,
            0x00,
            0x01,
            0xC1 | (version << 1),
            0x00,
            0x00,
            (program >> 8) as u8,
            program as u8,
            0xF0,
            0x00,
        ];
        section.extend([0x1B, 0xE0 | (pcr_pid >> 8) as u8, pcr_pid as u8, 0xF0, 0x00]);
        let finished = finish_section(section);
        let mut payload = vec![0x00];
        payload.extend_from_slice(&finished);
        ts_packet(pmt_pid, true, None, &payload)
    }

    fn pes_with_pcr(pid: u16, rai: bool, pcr_27mhz: u64, is_idr: bool) -> Vec<u8> {
        let mut payload = vec![0x00, 0x00, 0x01, 0xE0, 0x00, 0x00, 0x80, 0x80, 0x05, 0x21, 0x00, 0x01, 0x00, 0x01];
        payload.extend_from_slice(&[0x00, 0x00, 0x00, 0x01]);
        let nal_byte = if is_idr { 0x65 } else { 0x61 };
        payload.push(nal_byte);
        payload.extend_from_slice(&[0x88, 0x84]);

        let mut packet = vec![0x47, 0x40 | ((pid >> 8) as u8 & 0x1F), pid as u8, 0x30];
        let af_len = 184 - 1 - payload.len();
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
        packet
    }

    fn make_gop(gop_idx: u64, pcr_start_ticks: u64) -> Vec<u8> {
        const FRAME_TICKS: u64 = 1_080_000;
        const FRAMES_PER_GOP: u64 = 25;
        let mut gop = Vec::with_capacity(27 * TS_PACKET_SIZE);
        gop.extend_from_slice(&pat_packet((gop_idx % 32) as u8));
        gop.extend_from_slice(&pmt_packet(0));
        let gop_base_pcr = pcr_start_ticks.wrapping_add(gop_idx * FRAMES_PER_GOP * FRAME_TICKS);
        gop.extend_from_slice(&pes_with_pcr(0x100, true, gop_base_pcr, true));
        for frame in 1..FRAMES_PER_GOP {
            let frame_pcr = gop_base_pcr.wrapping_add(frame * FRAME_TICKS);
            gop.extend_from_slice(&pes_with_pcr(0x100, false, frame_pcr, false));
        }
        gop
    }

    fn ok_bytes(item: Option<Result<Bytes, StreamError>>) -> Bytes { item.unwrap().unwrap() }

    fn no_keyframe_chunk() -> Vec<u8> {
        let mut chunk = pat_packet(0);
        chunk.extend_from_slice(&pmt_packet(0));
        chunk.extend_from_slice(&pes_with_pcr(0x100, false, 0, false));
        chunk
    }

    #[tokio::test(start_paused = true)]
    async fn test_burst_start_emits_first_rap_in_first_chunk() {
        let (tx, rx) = futures::channel::mpsc::unbounded();
        let mut stream = FirstRapStream::new(rx);

        let mut burst = make_gop(0, 0);
        burst.extend_from_slice(&make_gop(1, 0));
        tx.unbounded_send(Ok(Bytes::from(burst.clone()))).unwrap();

        // The whole burst chunk is emitted at once, starting at the first PAT, with no time advance.
        assert_eq!(ok_bytes(stream.next().await), Bytes::from(burst));
        assert!(!stream.is_holding());

        let gop2 = make_gop(2, 0);
        tx.unbounded_send(Ok(Bytes::from(gop2.clone()))).unwrap();
        assert_eq!(ok_bytes(stream.next().await), Bytes::from(gop2));
    }

    #[tokio::test(start_paused = true)]
    async fn test_steady_start_emits_at_first_rap() {
        let (tx, rx) = futures::channel::mpsc::unbounded();
        let mut stream = FirstRapStream::new(rx);

        // Mid-GOP head packets without a PAT are held and then dropped.
        let gop0 = make_gop(0, 0);
        let head = gop0[3 * TS_PACKET_SIZE..6 * TS_PACKET_SIZE].to_vec();
        tx.unbounded_send(Ok(Bytes::from(head))).unwrap();

        let waker = futures::task::noop_waker();
        let mut cx = std::task::Context::from_waker(&waker);
        assert!(matches!(Pin::new(&mut stream).poll_next(&mut cx), Poll::Pending));
        assert!(stream.is_holding());

        let gop1 = make_gop(1, 0);
        tx.unbounded_send(Ok(Bytes::from(gop1.clone()))).unwrap();
        assert_eq!(ok_bytes(stream.next().await), Bytes::from(gop1));
        assert!(!stream.is_holding());
    }

    #[tokio::test(start_paused = true)]
    async fn test_garbage_prefix_before_sync_is_dropped() {
        let (tx, rx) = futures::channel::mpsc::unbounded();
        let mut stream = FirstRapStream::new(rx);

        let gop0 = make_gop(0, 0);
        let mut chunk = vec![0xAB_u8; 100];
        chunk.extend_from_slice(&gop0);
        tx.unbounded_send(Ok(Bytes::from(chunk))).unwrap();

        assert_eq!(ok_bytes(stream.next().await), Bytes::from(gop0));
    }

    #[tokio::test(start_paused = true)]
    async fn test_unaligned_chunk_boundaries() {
        let (tx, rx) = futures::channel::mpsc::unbounded();
        let mut stream = FirstRapStream::new(rx);

        let gop0 = make_gop(0, 0);
        tx.unbounded_send(Ok(Bytes::from(gop0[..100].to_vec()))).unwrap();
        tx.unbounded_send(Ok(Bytes::from(gop0[100..377].to_vec()))).unwrap();
        tx.unbounded_send(Ok(Bytes::from(gop0[377..].to_vec()))).unwrap();

        assert_eq!(ok_bytes(stream.next().await), Bytes::from(gop0));
    }

    #[tokio::test(start_paused = true)]
    async fn test_non_ts_passes_through_byte_identical() {
        let chunks = vec![
            Ok(Bytes::from_static(b"<!DOCTYPE html><html><body>Error</body></html>")),
            Ok(Bytes::from_static(b"second non-ts chunk")),
            Ok(Bytes::from_static(b"third non-ts chunk")),
        ];
        let stream = futures::stream::iter(chunks.clone());
        let mut first_rap = FirstRapStream::new(stream);

        let mut received = Vec::new();
        while let Some(item) = first_rap.next().await {
            received.extend_from_slice(&item.unwrap());
        }

        let expected: Vec<u8> = chunks.into_iter().flat_map(|c| c.unwrap().to_vec()).collect();
        assert_eq!(received, expected);
    }

    #[tokio::test(start_paused = true)]
    async fn test_non_ts_stream_in_100_byte_chunks_passes_through_byte_identical() {
        let (tx, rx) = futures::channel::mpsc::unbounded();
        let mut stream = FirstRapStream::new(rx);

        let mut payload = Vec::new();
        for i in 0..2000_u32 {
            payload.push((i % 251) as u8);
        }
        for chunk in payload.chunks(100) {
            tx.unbounded_send(Ok(Bytes::copy_from_slice(chunk))).unwrap();
        }
        drop(tx);

        let mut received = Vec::new();
        while let Some(item) = stream.next().await {
            received.extend_from_slice(&item.unwrap());
        }
        assert_eq!(received, payload);
    }

    #[tokio::test(start_paused = true)]
    async fn test_short_non_ts_eof_passes_through() {
        let chunk = Bytes::from(vec![0xAB_u8; 100]);
        let stream = futures::stream::iter(vec![Ok(chunk.clone())]);
        let mut first_rap = FirstRapStream::new(stream);

        assert_eq!(ok_bytes(first_rap.next().await), chunk);
        assert!(first_rap.next().await.is_none());
    }

    #[tokio::test(start_paused = true)]
    async fn test_first_rap_budget_deadline_emits_from_first_pat() {
        let (tx, rx) = futures::channel::mpsc::unbounded();
        let mut stream = FirstRapStream::new(rx);

        let chunk = no_keyframe_chunk();
        tx.unbounded_send(Ok(Bytes::from(chunk.clone()))).unwrap();

        let handle = tokio::spawn(async move { stream.next().await });
        tokio::task::yield_now().await;
        tokio::time::advance(START_BUDGET + Duration::from_secs(1)).await;

        let res = handle.await.unwrap();
        assert_eq!(ok_bytes(res), Bytes::from(chunk));
    }

    #[tokio::test(start_paused = true)]
    async fn test_inner_end_while_holding_emits_then_ends() {
        let chunk = no_keyframe_chunk();
        let stream = futures::stream::iter(vec![Ok(Bytes::from(chunk.clone()))]);
        let mut first_rap = FirstRapStream::new(stream);

        assert_eq!(ok_bytes(first_rap.next().await), Bytes::from(chunk));
        assert!(first_rap.next().await.is_none());
    }

    #[tokio::test(start_paused = true)]
    async fn test_inner_error_while_holding_emits_then_error() {
        let chunk = no_keyframe_chunk();
        let stream = futures::stream::iter(vec![
            Ok(Bytes::from(chunk.clone())),
            Err(StreamError::Stream("upstream boom".into())),
        ]);
        let mut first_rap = FirstRapStream::new(stream);

        assert_eq!(ok_bytes(first_rap.next().await), Bytes::from(chunk));
        match first_rap.next().await {
            Some(Err(StreamError::Stream(message))) => assert_eq!(message, "upstream boom"),
            other => panic!("expected the upstream error, got {other:?}"),
        }
    }

    #[tokio::test(start_paused = true)]
    async fn test_passthrough_after_emit_returns_inner_chunks_unchanged() {
        let (tx, rx) = futures::channel::mpsc::unbounded();
        let mut stream = FirstRapStream::new(rx);

        let gop0 = make_gop(0, 0);
        tx.unbounded_send(Ok(Bytes::from(gop0.clone()))).unwrap();
        assert_eq!(ok_bytes(stream.next().await), Bytes::from(gop0));

        let raw = Bytes::from_static(b"raw bytes after the first RAP");
        tx.unbounded_send(Ok(raw.clone())).unwrap();
        assert_eq!(ok_bytes(stream.next().await), raw);
    }

    fn poll_once<S>(stream: &mut FirstRapStream<S>) -> Poll<Option<Result<Bytes, StreamError>>>
    where
        S: Stream<Item = Result<Bytes, StreamError>> + Unpin + Send,
    {
        let waker = futures::task::noop_waker();
        let mut cx = std::task::Context::from_waker(&waker);
        Pin::new(stream).poll_next(&mut cx)
    }

    fn patless_chunk() -> Vec<u8> {
        let mut chunk = ts_packet(0x100, false, None, &[0x11; 20]);
        chunk.extend_from_slice(&ts_packet(0x100, false, None, &[0x22; 20]));
        chunk
    }

    #[tokio::test(start_paused = true)]
    async fn test_patless_ts_budget_timeout_emits_from_first_packet() {
        let (tx, rx) = futures::channel::mpsc::unbounded();
        let mut stream = FirstRapStream::new(rx);
        let chunk = patless_chunk();
        tx.unbounded_send(Ok(Bytes::from(chunk.clone()))).unwrap();

        assert!(matches!(poll_once(&mut stream), Poll::Pending), "holds before the budget");
        tokio::time::advance(START_BUDGET + Duration::from_secs(1)).await;
        match poll_once(&mut stream) {
            Poll::Ready(Some(Ok(bytes))) => assert_eq!(bytes, Bytes::from(chunk)),
            other => panic!("expected the held packets at the budget, got {other:?}"),
        }
    }

    #[tokio::test(start_paused = true)]
    async fn test_patless_ts_eof_emits_packets_plus_tail() {
        let mut chunk = patless_chunk();
        chunk.extend(std::iter::repeat_n(0xAB_u8, 100));
        let stream = futures::stream::iter(vec![Ok(Bytes::from(chunk.clone()))]);
        let mut first_rap = FirstRapStream::new(stream);

        let mut received = ok_bytes(first_rap.next().await).to_vec();
        received.extend_from_slice(&ok_bytes(first_rap.next().await));
        assert_eq!(received, chunk);
        assert!(first_rap.next().await.is_none());
    }

    #[tokio::test(start_paused = true)]
    async fn test_patless_ts_error_emits_packets_then_error() {
        let chunk = patless_chunk();
        let stream = futures::stream::iter(vec![
            Ok(Bytes::from(chunk.clone())),
            Err(StreamError::Stream("upstream boom".into())),
        ]);
        let mut first_rap = FirstRapStream::new(stream);

        assert_eq!(ok_bytes(first_rap.next().await), Bytes::from(chunk));
        match first_rap.next().await {
            Some(Err(StreamError::Stream(message))) => assert_eq!(message, "upstream boom"),
            other => panic!("expected the upstream error, got {other:?}"),
        }
    }

    #[tokio::test(start_paused = true)]
    async fn test_budget_holds_after_time_advance_before_first_chunk() {
        let (tx, rx) = futures::channel::mpsc::unbounded();
        let mut stream = FirstRapStream::new(rx);

        tokio::time::advance(Duration::from_secs(10)).await;
        let chunk = no_keyframe_chunk();
        tx.unbounded_send(Ok(Bytes::from(chunk.clone()))).unwrap();

        assert!(matches!(poll_once(&mut stream), Poll::Pending), "holds until the budget from the first chunk");
        tokio::time::advance(START_BUDGET + Duration::from_secs(1)).await;
        match poll_once(&mut stream) {
            Poll::Ready(Some(Ok(bytes))) => assert_eq!(bytes, Bytes::from(chunk)),
            other => panic!("expected the held chunk at the budget, got {other:?}"),
        }
    }

    #[tokio::test(start_paused = true)]
    async fn test_single_packet_stall_emits_at_budget() {
        let (tx, rx) = futures::channel::mpsc::unbounded();
        let mut stream = FirstRapStream::new(rx);
        let packet = pat_packet(0);
        tx.unbounded_send(Ok(Bytes::from(packet.clone()))).unwrap();

        assert!(matches!(poll_once(&mut stream), Poll::Pending), "holds the single packet");
        tokio::time::advance(START_BUDGET + Duration::from_secs(1)).await;
        match poll_once(&mut stream) {
            Poll::Ready(Some(Ok(bytes))) => assert_eq!(bytes, Bytes::from(packet)),
            other => panic!("expected the single packet at the budget, got {other:?}"),
        }
    }

    #[tokio::test(start_paused = true)]
    async fn test_short_non_ts_stall_emits_at_budget() {
        let (tx, rx) = futures::channel::mpsc::unbounded();
        let mut stream = FirstRapStream::new(rx);
        let chunk = Bytes::from(vec![0xAB_u8; 100]);
        tx.unbounded_send(Ok(chunk.clone())).unwrap();

        assert!(matches!(poll_once(&mut stream), Poll::Pending), "holds the short chunk");
        tokio::time::advance(START_BUDGET + Duration::from_secs(1)).await;
        match poll_once(&mut stream) {
            Poll::Ready(Some(Ok(bytes))) => assert_eq!(bytes, chunk),
            other => panic!("expected the short chunk at the budget, got {other:?}"),
        }
    }
}
