use super::{
    segmenter::{TsSegment, TsSegmenter},
    test_support::{
        h264, join, packets, pat, pcr_packet, pes, pes_with_pcr, pid_of, pmt, radio_pmt, video_pmt, AAC, AUDIO_PID,
        VIDEO_PID,
    },
};
use crate::packet::TS_PACKET_SIZE;
use std::time::Duration;

/// 40 ms of the 27 MHz clock.
const FRAME: u64 = 27_000 * 40;
const FRAMES_PER_GOP: u64 = 25;

/// One second of video from `clock` on: PAT, PMT, keyframe and 24 other frames.
fn second(clock: u64) -> Vec<Vec<u8>> {
    let mut packets = vec![pat(0), video_pmt(0)];
    packets.extend((0..FRAMES_PER_GOP).map(|frame| {
        let nal = if frame == 0 { h264(5) } else { h264(1) };
        pes_with_pcr(VIDEO_PID, frame == 0, clock + frame * FRAME, &[&nal])
    }));
    packets
}

fn seconds(count: u64, clock: u64) -> Vec<u8> {
    (0..count).flat_map(|index| second(clock + index * FRAMES_PER_GOP * FRAME)).collect::<Vec<_>>().concat()
}

fn segmenter() -> TsSegmenter { limited(1 << 20) }

fn limited(max_bytes: usize) -> TsSegmenter {
    TsSegmenter::new(Duration::from_secs(2), Duration::from_secs(10), Duration::from_secs(30), max_bytes)
}

fn run(segmenter: &mut TsSegmenter, bytes: &[u8]) -> Vec<TsSegment> {
    let mut segments = segmenter.push(bytes);
    segments.extend(segmenter.finish());
    segments
}

fn starts_with_pat(segment: &TsSegment) -> bool { pid_of(packets(&segment.data)[0]) == 0 }

fn close_to(duration: Duration, millis: u64) -> bool {
    duration.abs_diff(Duration::from_millis(millis)) <= Duration::from_millis(80)
}

#[test]
fn segments_start_at_keyframes_and_lose_nothing() {
    let stream = seconds(7, 0);
    let segments = run(&mut segmenter(), &stream);
    assert_eq!(segments.len(), 4);
    assert!(segments.iter().all(starts_with_pat));
    assert!(segments.iter().all(|segment| !segment.discontinuity));
    assert!(segments[..3].iter().all(|segment| close_to(segment.duration, 2000)), "{:?}", segments[0].duration);
    let joined: Vec<u8> = segments.iter().flat_map(|segment| segment.data.to_vec()).collect();
    assert_eq!(joined, stream);
}

#[test]
fn chunk_borders_and_broken_bytes_do_not_matter() {
    let stream = seconds(7, 0);
    let whole = run(&mut segmenter(), &stream);
    let mut dirty = vec![0x12; 77];
    dirty.extend_from_slice(&stream);
    let mut pieces = segmenter();
    let mut segments: Vec<TsSegment> = dirty.chunks(1000).flat_map(|chunk| pieces.push(chunk)).collect();
    segments.extend(pieces.finish());
    assert_eq!(segments, whole);
}

#[test]
fn the_part_before_the_first_keyframe_is_dropped() {
    let mut stream = second(0)[5..].concat();
    stream.extend(seconds(4, FRAMES_PER_GOP * FRAME));
    let segments = run(&mut segmenter(), &stream);
    assert!(starts_with_pat(&segments[0]));
    let length: usize = segments.iter().map(|segment| segment.data.len()).sum();
    assert_eq!(length, 4 * second(0).len() * TS_PACKET_SIZE);
}

#[test]
fn a_jump_of_the_clock_starts_a_marked_segment_at_once() {
    let mut stream = seconds(3, 0);
    stream.extend(seconds(4, 9_000 * FRAME));
    let segments = run(&mut segmenter(), &stream);
    let marks: Vec<bool> = segments.iter().map(|segment| segment.discontinuity).collect();
    assert_eq!(marks, [false, false, true, false]);
    assert!(close_to(segments[1].duration, 1000), "{:?}", segments[1].duration);
    assert!(close_to(segments[2].duration, 2000), "{:?}", segments[2].duration);
    assert_eq!(segments[2].data, join(&[second(9_000 * FRAME), second((9_000 + FRAMES_PER_GOP) * FRAME)].concat()));
}

#[test]
fn a_stream_without_keyframes_is_cut_by_time() {
    let mut stream = [pat(0), radio_pmt()].concat();
    stream.extend((0..600).flat_map(|frame| pes_with_pcr(VIDEO_PID, false, frame * FRAME, &[&h264(1)])));
    let segments = run(&mut segmenter(), &stream);
    assert_eq!(segments.len(), 3);
    assert!(close_to(segments[0].duration, 10_000), "{:?}", segments[0].duration);
    assert!(starts_with_pat(&segments[0]));
}

#[test]
fn sound_alone_is_cut_by_time_after_a_single_program_map() {
    let mut stream = [pat(0), pmt(0, &[(AAC, AUDIO_PID)])].concat();
    stream.extend((0..600).flat_map(|frame| pcr_packet(AUDIO_PID, frame * FRAME)));
    let segments = run(&mut segmenter(), &stream);
    assert_eq!(segments.len(), 3);
    assert!(close_to(segments[0].duration, 10_000), "{:?}", segments[0].duration);
    assert!(starts_with_pat(&segments[0]));
}

/// A keyframe with `frames` frames of 40 ms up to the next one.
fn long_group(frames: u64, clock: u64) -> Vec<u8> {
    let mut packets = second(clock);
    packets.extend(
        (FRAMES_PER_GOP..frames).map(|frame| pes_with_pcr(VIDEO_PID, false, clock + frame * FRAME, &[&h264(1)])),
    );
    packets.concat()
}

#[test]
fn keyframes_far_apart_are_no_reason_to_cut_between_them() {
    let stream = [long_group(300, 0), long_group(300, 300 * FRAME)].concat();
    let segments = run(&mut segmenter(), &stream);
    assert_eq!(segments.iter().map(|segment| segment.data.len()).collect::<Vec<_>>(), [stream.len() / 2; 2]);
    assert!(close_to(segments[0].duration, 12_000), "{:?}", segments[0].duration);
}

#[test]
fn a_picture_group_without_an_end_is_cut_all_the_same() {
    let segments = run(&mut segmenter(), &long_group(1000, 0));
    assert_eq!(segments.len(), 2);
    assert!(close_to(segments[0].duration, 30_000), "{:?}", segments[0].duration);
}

#[test]
fn a_segment_never_grows_past_the_byte_limit() {
    let limit = 10 * TS_PACKET_SIZE;
    let mut small = limited(limit);
    let segments = run(&mut small, &seconds(3, 0));
    assert!(segments.len() > 5);
    assert!(segments.iter().all(|segment| segment.data.len() <= limit));
}

#[test]
fn what_follows_a_jump_before_the_next_keyframe_counts_for_the_segment_it_is_in() {
    let mut stream = seconds(3, 0);
    // The source jumps in the middle of its picture group.
    stream.extend(second(9_000 * FRAME)[3..].concat());
    stream.extend(seconds(3, (9_000 + FRAMES_PER_GOP) * FRAME));
    let segments = run(&mut segmenter(), &stream);
    assert!(close_to(segments[1].duration, 1960), "{:?}", segments[1].duration);
    assert!(!segments[1].discontinuity && segments[2].discontinuity);
    assert!(close_to(segments[2].duration, 2000), "{:?}", segments[2].duration);
}

#[test]
fn a_second_jump_keeps_the_time_since_the_first() {
    let without_keyframe =
        |start: u64| (0..100).flat_map(move |frame| pes_with_pcr(VIDEO_PID, false, start + frame * FRAME, &[&h264(1)]));
    let mut stream = seconds(3, 0);
    stream.extend(without_keyframe(9_000 * FRAME));
    stream.extend(without_keyframe(20_000 * FRAME));
    stream.extend(seconds(1, 40_000 * FRAME));
    let segments = run(&mut segmenter(), &stream);
    // One second before the jumps and twice 99 frames of 40 ms after them.
    assert!(close_to(segments[1].duration, 1000 + 2 * 3960), "{:?}", segments[1].duration);
}

#[test]
fn a_segment_lasts_until_its_last_keyframe() {
    // Keyframes every 37 frames, 1.48 seconds apart.
    let stream: Vec<u8> = (0..222)
        .flat_map(|frame| {
            let key = frame % 37 == 0;
            let mut packets = if key { vec![pat(0), video_pmt(0)] } else { Vec::new() };
            packets.push(pes_with_pcr(VIDEO_PID, key, frame * FRAME, &[&h264(if key { 5 } else { 1 })]));
            packets
        })
        .collect::<Vec<_>>()
        .concat();
    let segments = run(&mut segmenter(), &stream);
    let millis: Vec<u128> = segments.iter().map(|segment| segment.duration.as_millis()).collect();
    assert_eq!(millis, [1480, 1480, 1480, 1480, 1480, 1440]);
}

#[test]
fn a_clock_in_its_own_packet_after_the_keyframe_times_it() {
    let clock = |half_seconds: u64| pcr_packet(VIDEO_PID, half_seconds * 13_500_000);
    let stream: Vec<u8> = (0..8)
        .flat_map(|second| {
            let keyframe = pes(VIDEO_PID, true, true, &[&h264(5)]);
            [pat(0), video_pmt(0), keyframe, clock(second * 2), clock(second * 2 + 1)]
        })
        .collect::<Vec<_>>()
        .concat();
    let segments = run(&mut segmenter(), &stream);
    assert_eq!(segments.len(), 4);
    assert!(segments[..3].iter().all(|segment| segment.duration == Duration::from_secs(2)), "{segments:?}");
}
