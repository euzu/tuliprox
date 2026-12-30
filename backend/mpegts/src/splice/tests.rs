use super::{test_support::*, SpliceOutput, TsSpliceAligner};
use crate::packet::{is_idr_start, mpeg2_crc32, ts_null_packet_bytes, TS_NULL_PACKET, TS_PACKET_SIZE};
use bytes::Bytes;
use std::time::{Duration, Instant};

fn emitted(output: SpliceOutput) -> Bytes {
    match output {
        SpliceOutput::Emit(bytes) => bytes,
        SpliceOutput::EmitTwo(first, second) => Bytes::from([first, second].concat()),
        SpliceOutput::Hold => panic!("expected emitted packets"),
    }
}

/// Version of the single-packet section in `packet`, after checking its CRC.
fn section_version(packet: &[u8]) -> u8 {
    let payload_start = if packet[3] & 0x20 != 0 { 5 + usize::from(packet[4]) } else { 4 };
    let section = &packet[payload_start + 1 + usize::from(packet[payload_start])..];
    let length = 3 + ((usize::from(section[1] & 0x0F) << 8) | usize::from(section[2]));
    assert_eq!(mpeg2_crc32(&section[..length]), 0, "section CRC verifies");
    (section[5] >> 1) & 0x1F
}

fn discontinuity(packet: &[u8]) -> bool { packet[3] & 0x20 != 0 && packet[4] >= 1 && packet[5] & 0x80 != 0 }

fn aligner() -> TsSpliceAligner {
    TsSpliceAligner::new(1024 * 1024, Duration::from_secs(5), Duration::from_secs(5), Duration::ZERO)
}

/// An aligner that already streamed a first member with PAT/PMT `version` and is switching.
fn switched_aligner(version: u8, now: Instant) -> TsSpliceAligner {
    let mut aligner = aligner();
    emitted(aligner.push(join(&[pat(version), video_pmt(version), pes(VIDEO_PID, true, false, &[&h264(5)])]), now));
    aligner.begin_member(now);
    aligner
}

#[test]
fn null_packet_is_valid_ts() {
    assert_eq!(TS_NULL_PACKET.len(), TS_PACKET_SIZE);
    assert_eq!(TS_NULL_PACKET[0], 0x47);
    assert_eq!(pid_of(&TS_NULL_PACKET), 0x1FFF);
    assert_eq!(ts_null_packet_bytes().as_ptr(), TS_NULL_PACKET.as_ptr());
}

#[test]
fn crc32_matches_known_pat() {
    let section = [0x00, 0xB0, 0x0D, 0x00, 0x01, 0xC1, 0x00, 0x00, 0x00, 0x01, 0xF0, 0x00];
    assert_eq!(mpeg2_crc32(&section), 0x2AB1_04B2);
}

#[test]
fn passthrough_emits_aligned_chunk_zero_copy() {
    let mut aligner = aligner();
    let chunk = join(&[pat(0), video_pmt(0), video_cont(false)]);
    let out = emitted(aligner.push(chunk.clone(), Instant::now()));
    assert_eq!(out.as_ptr(), chunk.as_ptr());
    assert_eq!(out, chunk);
}

#[test]
fn realigns_unaligned_input_to_188() {
    let mut aligner = aligner();
    let stream = join(&[pat(0), video_pmt(0), video_cont(false)]);
    let now = Instant::now();
    let first = emitted(aligner.push(stream.slice(..200), now));
    assert_eq!(&first[..], &stream[..188]);
    assert!(matches!(aligner.push(stream.slice(200..300), now), SpliceOutput::Hold));
    let rest = emitted(aligner.push(stream.slice(300..), now));
    assert_eq!(&rest[..], &stream[188..]);
}

#[test]
fn drops_garbage_before_sync() {
    let mut aligner = aligner();
    let packets_in = [pat(0), video_pmt(0), video_cont(false), video_cont(false)].concat();
    let mut input = vec![0x00; 17];
    input.extend_from_slice(&packets_in);
    let out = emitted(aligner.push(Bytes::from(input), Instant::now()));
    assert_eq!(&out[..], &packets_in[..]);
}

#[test]
fn waits_for_keyframe_with_rai() {
    let now = Instant::now();
    let mut aligner = switched_aligner(0, now);
    assert!(matches!(aligner.push(join(&[pat(0), video_pmt(0), video_cont(false)]), now), SpliceOutput::Hold));
    let out = emitted(aligner.push(join(&[pes(VIDEO_PID, true, false, &[&h264(1)])]), now));
    let out = packets(&out);
    assert_eq!(out.len(), 5);
    assert_eq!((pid_of(out[0]), pid_of(out[1])), (0, PMT_PID));
    assert_eq!(pid_of(out[2]), VIDEO_PID);
    assert_eq!(out[2][3] & 0x30, 0x20, "prepended marker is adaptation-field only");
    assert!(discontinuity(out[2]), "prepended marker carries discontinuity");
    assert_eq!(cc_of(out[2]), 0);
    assert_eq!(cc_of(out[3]), 1);
    assert_eq!(cc_of(out[4]), 2);
}

#[test]
fn detects_h264_idr_without_rai() {
    assert!(is_idr_start(H264, &pes(VIDEO_PID, false, false, &[&h264(9), &h264(7), &h264(8), &h264(5)])[4..]));
    let now = Instant::now();
    let mut aligner = switched_aligner(0, now);
    let out = aligner.push(join(&[pat(0), video_pmt(0), pes(VIDEO_PID, false, false, &[&h264(7), &h264(5)])]), now);
    let out = emitted(out);
    let out = packets(&out);
    assert_eq!(out.len(), 4);
    assert_eq!(pid_of(out[2]), VIDEO_PID);
    assert_eq!(out[2][3] & 0x30, 0x20);
    assert!(discontinuity(out[2]));
    assert_eq!((cc_of(out[2]), cc_of(out[3])), (0, 1));
}

#[test]
fn detects_hevc_idr_without_rai() {
    for nal_type in [19, 20, 21] {
        assert!(is_idr_start(HEVC, &pes(VIDEO_PID, false, false, &[&hevc(32), &hevc(nal_type)])[4..]));
    }
    let now = Instant::now();
    let mut aligner = switched_aligner(0, now);
    let pmt = pmt(0, &[(HEVC, VIDEO_PID)]);
    let out = aligner.push(join(&[pat(0), pmt, pes(VIDEO_PID, false, false, &[&hevc(19)])]), now);
    let out = emitted(out);
    let out = packets(&out);
    assert_eq!(out.len(), 4);
    assert_eq!(out[2][3] & 0x30, 0x20);
    assert!(discontinuity(out[2]));
    assert_eq!((cc_of(out[2]), cc_of(out[3])), (0, 1));
}

#[test]
fn ignores_non_idr_slices() {
    assert!(!is_idr_start(H264, &pes(VIDEO_PID, false, false, &[&h264(9), &h264(1)])[4..]));
    assert!(!is_idr_start(HEVC, &pes(VIDEO_PID, false, false, &[&hevc(1)])[4..]));
    let now = Instant::now();
    let mut aligner = switched_aligner(0, now);
    let out = aligner.push(join(&[pat(0), video_pmt(0), pes(VIDEO_PID, false, false, &[&h264(1)])]), now);
    assert!(matches!(out, SpliceOutput::Hold));
}

#[test]
fn emits_from_pat_before_keyframe() {
    let now = Instant::now();
    let mut aligner = switched_aligner(0, now);
    let input = [
        video_cont(false),
        pat(0),
        video_pmt(0),
        video_cont(false),
        pat(0),
        video_pmt(0),
        pes(VIDEO_PID, true, false, &[&h264(5)]),
        video_cont(false),
    ];
    let out = emitted(aligner.push(join(&input), now));
    let out = packets(&out);
    assert_eq!(out.len(), 4);
    assert_eq!(pid_of(out[0]), 0);
    assert_eq!(pid_of(out[1]), PMT_PID);
    assert_eq!(pid_of(out[2]), VIDEO_PID);
}

#[test]
fn audio_only_member_starts_at_pmt() {
    let now = Instant::now();
    let mut aligner = switched_aligner(0, now);
    let audio_pmt = pmt(0, &[(AAC, AUDIO_PID)]);
    let out = aligner.push(join(&[ts(AUDIO_PID, false, None, &[1; 10]), pat(0), audio_pmt]), now);
    let out = emitted(out);
    let out = packets(&out);
    assert_eq!(out.len(), 2);
    assert_eq!(pid_of(out[0]), 0);
}

#[test]
fn falls_back_after_byte_budget_from_first_pat() {
    let now = Instant::now();
    let mut aligner =
        TsSpliceAligner::new(5 * TS_PACKET_SIZE, Duration::from_secs(5), Duration::from_secs(5), Duration::ZERO);
    emitted(aligner.push(join(&[pat(0), video_pmt(0)]), now));
    aligner.begin_member(now);
    let input = [video_cont(false), pat(0), video_pmt(0), video_cont(false), video_cont(false), video_cont(false)];
    let out = emitted(aligner.push(join(&input), now));
    let out = packets(&out);
    assert_eq!(out.len(), 6);
    assert_eq!(pid_of(out[0]), 0);
    assert_eq!(pid_of(out[2]), VIDEO_PID);
    assert_eq!(out[2][3] & 0x30, 0x20);
    assert!(discontinuity(out[2]));
}

#[test]
fn falls_back_after_time_budget() {
    let now = Instant::now();
    let mut aligner = switched_aligner(0, now);
    assert!(matches!(aligner.push(join(&[video_cont(false), pat(0)]), now), SpliceOutput::Hold));
    let later = now + Duration::from_secs(6);
    let out = emitted(aligner.push(join(&[video_cont(false)]), later));
    let out = packets(&out);
    assert_eq!(out.len(), 3);
    assert_eq!(pid_of(out[0]), 0);
    assert_eq!(pid_of(out[1]), VIDEO_PID);
    assert_eq!(out[1][3] & 0x30, 0x20);
    assert!(discontinuity(out[1]));
    assert_eq!((cc_of(out[1]), cc_of(out[2])), (0, 1));
}

#[test]
fn first_rap_timeout_without_pat_emits_from_first_packet_on_poll_hold() {
    let now = Instant::now();
    let budget = Duration::from_secs(5);
    let packets_in = join(&[video_cont(false), video_cont(false)]);

    let mut aligner = switched_aligner(0, now);
    assert!(matches!(aligner.push(packets_in.clone(), now), SpliceOutput::Hold));
    assert_eq!(aligner.poll_hold(now + Duration::from_millis(4999)), None, "holds within the budget");
    assert!(aligner.is_aligning());
    let held = aligner.poll_hold(now + budget).expect("starts at the first packet");
    let held = packets(&held);
    assert_eq!(held.len(), 3, "marker plus the two held packets");
    assert_eq!(pid_of(held[0]), VIDEO_PID);
    assert_eq!(held[0][3] & 0x30, 0x20);
    assert!(discontinuity(held[0]));
    assert_eq!((cc_of(held[0]), cc_of(held[1]), cc_of(held[2])), (0, 1, 2));
    assert!(!aligner.is_aligning());

    // A member that ends before it sent a PAT emits nothing.
    let mut ended = switched_aligner(0, now);
    assert!(matches!(ended.push(packets_in, now), SpliceOutput::Hold));
    assert_eq!(ended.finish_at(now + budget), None);
}

#[test]
fn first_rap_budget_ignores_partial_read_before_first_packet() {
    let now = Instant::now();
    let budget = Duration::from_secs(5);
    let packet = join(&[video_cont(false)]);

    // First member: a read shorter than one packet must not start the budget clock.
    let mut aligner = TsSpliceAligner::new(1024 * 1024, budget, budget, Duration::ZERO);
    aligner.begin_first_rap();
    assert!(matches!(aligner.push(Bytes::from(packet[..100].to_vec()), now), SpliceOutput::Hold));
    assert_eq!(aligner.hold_deadline(now), None, "no clock before the first complete packet");

    // The completing read lands after the budget measured from the partial read; the hold still
    // runs from the first complete packet.
    let first_packet = now + budget + Duration::from_secs(6);
    assert!(matches!(aligner.push(Bytes::from(packet[100..].to_vec()), first_packet), SpliceOutput::Hold));
    assert_eq!(aligner.poll_hold(first_packet + Duration::from_millis(4999)), None, "holds within the budget");
    assert_eq!(
        aligner.poll_hold(first_packet + budget),
        Some(packet),
        "released one budget after the first complete packet"
    );
}

#[test]
fn first_rap_budget_starts_at_first_packet_after_begin_member() {
    let now = Instant::now();
    let budget = Duration::from_secs(5);
    let packet = join(&[video_cont(false)]);

    // Switched member: begin_member alone must not start the budget clock either.
    let mut aligner = switched_aligner(0, now);
    assert_eq!(aligner.hold_deadline(now), None, "no clock before the new member sends a packet");
    assert!(matches!(aligner.push(Bytes::from(packet[..100].to_vec()), now), SpliceOutput::Hold));
    assert_eq!(aligner.hold_deadline(now), None, "no clock before the first complete packet");

    let first_packet = now + budget + Duration::from_secs(6);
    assert!(matches!(aligner.push(Bytes::from(packet[100..].to_vec()), first_packet), SpliceOutput::Hold));
    assert_eq!(aligner.poll_hold(first_packet + Duration::from_millis(4999)), None, "holds within the budget");
    let held = aligner.poll_hold(first_packet + budget).expect("released one budget after the first complete packet");
    let held = packets(&held);
    assert_eq!(held.len(), 2, "marker plus the held packet");
    assert_eq!(held[0][3] & 0x30, 0x20);
    assert!(discontinuity(held[0]));
    assert_eq!((cc_of(held[0]), cc_of(held[1])), (0, 1));
}

#[test]
fn repeated_pat_inside_open_pes_still_completes_first_rap_on_continuation() {
    let now = Instant::now();
    let mut aligner =
        TsSpliceAligner::new(1024 * 1024, Duration::from_secs(5), Duration::from_secs(5), Duration::from_secs(1));
    let sei = [vec![0x06], vec![0x05; 150]].concat();
    let pes_start = pes(VIDEO_PID, false, false, &[&h264(9), &sei]);
    let idr_continuation = ts(VIDEO_PID, false, None, &[0x00, 0x00, 0x00, 0x01, 0x65, 0x88, 0x84]);
    let input = join(&[pat(0), video_pmt(0), pes_start, pat(0), idr_continuation]);

    let out = emitted(aligner.push(input, now));
    let out = packets(&out);
    assert_eq!(out.len(), 5);
    assert_eq!(pid_of(out[0]), 0);
    assert!(!aligner.is_aligning());
}

#[test]
fn sets_discontinuity_in_place_or_via_prepended_marker() {
    let now = Instant::now();
    let mut aligner = switched_aligner(0, now);
    let input = [
        pat(0),
        video_pmt(0),
        pes(VIDEO_PID, true, false, &[&h264(5)]),
        ts(AUDIO_PID, true, None, &[1; 20]),
        ts(AUDIO_PID, false, Some(0x00), &[1; 20]),
        video_cont(true),
    ];
    let out = emitted(aligner.push(join(&input), now));
    let out = packets(&out);
    assert_eq!(out.len(), 7, "one prepended marker for the payload-only audio packet");
    assert!(discontinuity(out[2]), "first video packet has an adaptation field");
    assert_eq!(pid_of(out[3]), AUDIO_PID);
    assert_eq!(out[3][3] & 0x30, 0x20, "audio marker is adaptation-field only");
    assert_eq!(out[3][4], 183);
    assert!(discontinuity(out[3]), "audio marker carries discontinuity");
    assert_eq!(pid_of(out[4]), AUDIO_PID);
    assert!(!discontinuity(out[4]), "first audio payload packet itself has no adaptation field");
    // Member 1 had no audio packet: marker is the predecessor of the first payload CC.
    assert_eq!((cc_of(out[3]), cc_of(out[4])), (15, 0));
    assert!(!discontinuity(out[5]), "audio was already seen");
    assert!(!discontinuity(out[6]), "video was already seen");
    assert_eq!(cc_of(out[5]), 1, "second audio payload packet advances CC by one");
}

#[test]
fn second_member_pat_and_pmt_get_new_version_and_valid_crc() {
    let now = Instant::now();
    let mut aligner = switched_aligner(0, now);
    let out = emitted(aligner.push(join(&[pat(0), video_pmt(0), pes(VIDEO_PID, true, false, &[&h264(5)])]), now));
    let out = packets(&out);
    assert_eq!(section_version(out[0]), 1);
    assert_eq!(section_version(out[1]), 1);
    let later = emitted(aligner.push(join(&[pat(0), video_pmt(0)]), now));
    let later = packets(&later);
    assert_eq!((section_version(later[0]), section_version(later[1])), (1, 1));
}

#[test]
fn member_version_change_is_preserved_with_offset() {
    let now = Instant::now();
    let mut aligner = switched_aligner(4, now);
    emitted(aligner.push(join(&[pat(31), video_pmt(31), pes(VIDEO_PID, true, false, &[&h264(5)])]), now));
    let out = emitted(aligner.push(join(&[pat(0), video_pmt(0)]), now));
    let out = packets(&out);
    assert_eq!((section_version(out[0]), section_version(out[1])), (6, 6));
}

#[test]
fn first_member_is_not_rewritten() {
    let mut aligner = aligner();
    let input = join(&[pat(7), video_pmt(9), pes(VIDEO_PID, true, false, &[&h264(5)])]);
    let out = emitted(aligner.push(input.clone(), Instant::now()));
    assert_eq!(out, input);
}

#[test]
fn multi_packet_section_passes_unchanged() {
    let now = Instant::now();
    let mut aligner = switched_aligner(0, now);
    let mut long_pmt = video_pmt(0);
    long_pmt[7] = 0xBF; // section_length claims more bytes than the packet holds
    emitted(aligner.push(join(&[pat(0), video_pmt(0), pes(VIDEO_PID, true, false, &[&h264(5)])]), now));
    let out = emitted(aligner.push(Bytes::from(long_pmt.clone()), now));
    let mut expected = long_pmt;
    expected[3] = (expected[3] & 0xF0) | 2;
    assert_eq!(&out[..], &expected[..], "only the CC advances: member 2 PMT CCs are 1 then 2");
}

#[test]
fn passthrough_splits_unaligned_chunk_without_copying_body() {
    let mut aligner = aligner();
    let stream = join(&[pat(0), video_pmt(0), video_cont(false), video_cont(false), video_cont(false)]);
    let now = Instant::now();
    let first = emitted(aligner.push(stream.slice(..300), now));
    assert_eq!(&first[..], &stream[..188]);
    let second = stream.slice(300..);
    let SpliceOutput::EmitTwo(head, body) = aligner.push(second.clone(), now) else {
        panic!("expected the completed packet and the aligned rest")
    };
    assert_eq!(&head[..], &stream[188..376]);
    assert_eq!(&body[..], &stream[376..]);
    assert_eq!(body.as_ptr(), second[76..].as_ptr(), "the aligned rest is not copied");
}

#[test]
fn h264_sps_counts_as_keyframe_start() {
    assert!(is_idr_start(H264, &pes(VIDEO_PID, false, false, &[&h264(9), &h264(7)])[4..]));
    assert!(is_idr_start(HEVC, &pes(VIDEO_PID, false, false, &[&hevc(32)])[4..]));
}

#[test]
fn detects_idr_in_second_packet_of_pes() {
    let now = Instant::now();
    let mut aligner = switched_aligner(0, now);
    // AUD and a large SEI fill the PES start packet; the IDR slice follows in the next packet.
    let sei = [vec![0x06], vec![0x05; 150]].concat();
    let pes_start = pes(VIDEO_PID, false, false, &[&h264(9), &sei]);
    let idr_continuation = ts(VIDEO_PID, false, None, &[0x00, 0x00, 0x00, 0x01, 0x65, 0x88, 0x84]);
    let input = [pat(0), video_pmt(0), pes_start, idr_continuation, video_cont(false)];
    let out = emitted(aligner.push(join(&input), now));
    let out = packets(&out);
    assert_eq!(out.len(), 6, "the splice starts at the PAT before the PES start, plus the video marker");
    assert_eq!(pid_of(out[0]), 0);
    assert_eq!(out[2][3] & 0x30, 0x20);
    assert!(discontinuity(out[2]));
    assert_eq!((cc_of(out[2]), cc_of(out[3])), (0, 1));
}

#[test]
fn psi_rewrite_of_unique_chunk_does_not_copy() {
    let now = Instant::now();
    let mut aligner = switched_aligner(0, now);
    emitted(aligner.push(join(&[pat(0), video_pmt(0), pes(VIDEO_PID, true, false, &[&h264(5)])]), now));
    let chunk = join(&[pat(0), video_pmt(0), video_cont(false)]);
    let input_ptr = chunk.as_ptr();
    let out = emitted(aligner.push(chunk, now));
    assert_eq!(out.as_ptr(), input_ptr, "the versions are rewritten in place");
    let out = packets(&out);
    assert_eq!((section_version(out[0]), section_version(out[1])), (1, 1));
}

const FRAME_TICKS: u64 = 1_080_000; // 40 ms at 27 MHz
const FRAMES_PER_GOP: u64 = 25; // 1 second per GOP
const PCR_HZ: u64 = 27_000_000;

fn make_pcr_gop(gop_idx: u64, pat_version: u8, pcr_start_ticks: u64) -> Vec<Vec<u8>> {
    let mut gop = Vec::with_capacity(27);
    gop.push(pat(pat_version));
    gop.push(video_pmt(0));
    let gop_base_pcr = pcr_start_ticks.wrapping_add(gop_idx * FRAMES_PER_GOP * FRAME_TICKS);
    gop.push(pes_with_pcr(VIDEO_PID, true, gop_base_pcr, &[&h264(5)]));
    for frame in 1..FRAMES_PER_GOP {
        let frame_pcr = gop_base_pcr.wrapping_add(frame * FRAME_TICKS);
        gop.push(pes_with_pcr(VIDEO_PID, false, frame_pcr, &[&h264(1)]));
    }
    gop
}

#[test]
fn switched_member_with_target_trims_burst_and_continues_psi_versions() {
    let target = Duration::from_secs(3);
    let mut aligner = TsSpliceAligner::new(10 * 1024 * 1024, Duration::from_secs(10), Duration::from_secs(10), target);

    let base = Instant::now();
    // The first member starts at its first RAP at once: the first GOP chunk emits in full.
    let m1_gop0 = make_pcr_gop(0, 0, 0);
    assert_eq!(emitted(aligner.push(join(&m1_gop0), base)), join(&m1_gop0));
    assert!(!aligner.is_aligning());
    let m1_gop1 = make_pcr_gop(1, 0, 0);
    assert_eq!(emitted(aligner.push(join(&m1_gop1), base + Duration::from_millis(1050))), join(&m1_gop1));

    let switch_time = base + Duration::from_millis(1050) + Duration::from_secs(5);
    aligner.begin_member(switch_time);
    assert!(aligner.is_aligning());

    let gops: Vec<Vec<Vec<u8>>> = (0..20).map(|i| make_pcr_gop(i, 0, 0)).collect();
    for (i, gop) in gops.iter().enumerate() {
        let now = switch_time + Duration::from_millis(50 * i as u64);
        let output = aligner.push(join(gop), now);
        assert!(matches!(output, SpliceOutput::Hold), "member 2 held during burst at GOP {i}");
    }

    let gop20 = make_pcr_gop(20, 0, 0);
    let now = switch_time + Duration::from_millis(2050);
    let output = aligner.push(join(&gop20), now);
    assert!(!aligner.is_aligning(), "settled and emitted");

    let out = emitted(output);
    let out_packets = packets(&out);

    // Newest PCR is in GOP 20 (about 20.96 s); the start is the newest RAP at least 3 s behind: GOP 18.
    assert_eq!(out_packets.len(), 3 * 27, "member 2 starts at GOP 18 and emits GOPs 18 to 20");
    assert_eq!(pid_of(out_packets[0]), 0, "first emitted packet is PAT");
    assert_eq!(pid_of(out_packets[1]), PMT_PID, "second packet is PMT");
    assert_eq!(pid_of(out_packets[2]), VIDEO_PID, "third packet is keyframe");

    assert_eq!(section_version(out_packets[0]), 1, "PAT version continues after member 1's version 0");
    assert_eq!(section_version(out_packets[1]), 1, "PMT version continues after member 1's version 0");

    assert!(discontinuity(out_packets[2]), "first video packet has discontinuity flag set");
}

#[test]
fn first_member_with_target_starts_at_first_rap_without_rewriting_psi() {
    let target = Duration::from_secs(3);
    let mut aligner = TsSpliceAligner::new(10 * 1024 * 1024, Duration::from_secs(10), Duration::from_secs(10), target);
    assert!(aligner.is_aligning(), "first member aligns to the first RAP when target > 0");

    let base = Instant::now();
    // One burst chunk of three GOPs: the first RAP completes inside it, so it emits at once in full.
    let mut burst = make_pcr_gop(0, 7, 0);
    burst.extend(make_pcr_gop(1, 7, 0));
    burst.extend(make_pcr_gop(2, 7, 0));
    let out = emitted(aligner.push(join(&burst), base));
    assert!(!aligner.is_aligning(), "first member passes through after the first RAP");
    assert_eq!(out, join(&burst));

    let out_packets = packets(&out);
    assert_eq!(out_packets.len(), 3 * 27, "first member emits from the first RAP of the burst");
    assert_eq!(pid_of(out_packets[0]), 0);
    assert_eq!(pid_of(out_packets[1]), PMT_PID);
    assert_eq!(pid_of(out_packets[2]), VIDEO_PID);

    assert_eq!(section_version(out_packets[0]), 7, "first member PAT version is not rewritten");
    assert!(!discontinuity(out_packets[2]), "first member has no discontinuity flag");
}

#[test]
fn target_zero_starts_first_member_immediately_in_passthrough() {
    let mut aligner = TsSpliceAligner::new(1024 * 1024, Duration::from_secs(5), Duration::from_secs(5), Duration::ZERO);
    assert!(!aligner.is_aligning());
    let chunk = join(&[pat(0), video_pmt(0), video_cont(false)]);
    let out = emitted(aligner.push(chunk.clone(), Instant::now()));
    assert_eq!(out, chunk);
}

#[test]
fn buffer_estimate_tracks_burst_realtime_and_drain() {
    let mut aligner =
        TsSpliceAligner::new(10 * 1024 * 1024, Duration::from_secs(10), Duration::from_secs(10), Duration::ZERO);
    let t0 = Instant::now();

    let frame_dur = Duration::from_nanos(FRAME_TICKS * 1_000 / 27);
    assert_eq!(frame_dur, Duration::from_millis(40));

    // Emit 10 s of media (10 GOPs) within 1 s wall time.
    for i in 0..10 {
        let t = t0 + Duration::from_millis(100 * i);
        let gop = make_pcr_gop(i, 0, 0);
        let out = aligner.push(join(&gop), t);
        let _ = emitted(out);
    }

    let t_burst_end = t0 + Duration::from_secs(1);
    // In GOP 0, packet 2 is the initial PCR baseline (0 delta). Across 10 GOPs there are
    // 10 * FRAMES_PER_GOP - 1 frame advances of FRAME_TICKS.
    let expected_media = Duration::from_nanos((10 * FRAMES_PER_GOP - 1) * FRAME_TICKS * 1_000 / 27);
    let expected_buffer = expected_media.saturating_sub(Duration::from_secs(1));

    let est = aligner.buffer_at(t_burst_end);
    assert_eq!(est, expected_buffer);
    assert!(expected_media.abs_diff(Duration::from_secs(10)) <= frame_dur);

    // Real time: emit 1 GOP (1 s media) over 1 s wall time.
    let t_real = t_burst_end + Duration::from_secs(1);
    let gop10 = make_pcr_gop(10, 0, 0);
    let out = aligner.push(join(&gop10), t_real);
    let _ = emitted(out);

    // 1 s media advance minus 1 s wall delta leaves the estimated buffer unchanged.
    let est_real = aligner.buffer_at(t_real);
    assert_eq!(est_real, expected_buffer);

    // Wall time passes with nothing emitted: drains exactly with wall elapsed.
    let t_pause = t_real + Duration::from_secs(3);
    let est_pause = aligner.buffer_at(t_pause);
    assert_eq!(est_pause, expected_buffer.saturating_sub(Duration::from_secs(3)));

    // Drains to zero when nothing is emitted for longer than the buffer.
    let t_drained = t_real + Duration::from_secs(20);
    let est_drained = aligner.buffer_at(t_drained);
    assert_eq!(est_drained, Duration::ZERO);

    // Never negative.
    let t_much_later = t_real + Duration::from_secs(100);
    let est_later = aligner.buffer_at(t_much_later);
    assert_eq!(est_later, Duration::ZERO);
}

#[test]
fn switch_with_buffer_accounts_for_player_lead() {
    let target = Duration::from_secs(3);
    let mut aligner = TsSpliceAligner::new(10 * 1024 * 1024, Duration::from_secs(10), Duration::from_secs(10), target);

    let base = Instant::now();
    // First member streams GOPs 0..17 in real time, then bursts GOPs 18..20 at one instant.
    for i in 0..18 {
        let now = base + Duration::from_secs(i);
        let gop = make_pcr_gop(i, 0, 0);
        assert_eq!(emitted(aligner.push(join(&gop), now)), join(&gop));
    }
    let emit_time = base + Duration::from_secs(18);
    for i in 18..=20 {
        let gop = make_pcr_gop(i, 0, 0);
        assert_eq!(emitted(aligner.push(join(&gop), emit_time)), join(&gop));
    }
    assert!(!aligner.is_aligning());

    // The drained buffer plus GOPs 18..20 is 75 frames of PCR advances.
    let initial_buffer = Duration::from_nanos(3 * FRAMES_PER_GOP * FRAME_TICKS * 1_000 / 27);
    assert_eq!(aligner.buffer_at(emit_time), initial_buffer);

    // Stream for 10 s in real time (GOPs 21..30 at 1 s intervals).
    for k in 1..=10 {
        let now = emit_time + Duration::from_secs(k);
        let out = aligner.push(join(&make_pcr_gop(20 + k, 0, 0)), now);
        let _ = emitted(out);
    }

    let last_stream_time = emit_time + Duration::from_secs(10);
    assert_eq!(aligner.buffer_at(last_stream_time), initial_buffer);

    // Switch with full 3 s buffer (no gap before switch).
    let switch_time = last_stream_time;
    assert_eq!(aligner.buffer_at(switch_time), initial_buffer);

    aligner.begin_member(switch_time);
    assert!(aligner.is_aligning());

    // New member bursts 20 GOPs.
    for i in 0..20 {
        let now = switch_time + Duration::from_millis(50 * i);
        let output = aligner.push(join(&make_pcr_gop(i, 0, 0)), now);
        assert!(matches!(output, SpliceOutput::Hold));
    }

    // 1960 ms hold: player drains 1.96 s of its 3 s buffer, leaving 1.04 s.
    let settle_time = switch_time + Duration::from_millis(1960);
    let output = aligner.push(join(&make_pcr_gop(20, 0, 0)), settle_time);
    assert!(!aligner.is_aligning());

    let out = emitted(output);
    let out_packets = packets(&out);

    // The effective target evaluated at emit is 3 s - 1.04 s = 1.96 s.
    // In GOP 20 (newest PCR ~20.96 s), newest RAP <= 19.0 s is GOP 19 (at 18.96 s).
    // It emits GOPs 19 and 20 (2 GOPs = 54 packets), NOT GOP 18 (3 GOPs = 81 packets).
    assert_eq!(out_packets.len(), 2 * 27, "member 2 starts at GOP 19, not GOP 18");
    assert_eq!(pid_of(out_packets[0]), 0);
    assert_eq!(pid_of(out_packets[1]), PMT_PID);
    assert_eq!(pid_of(out_packets[2]), VIDEO_PID);
}

#[test]
fn three_switches_in_a_row_keep_buffer_bounded() {
    let target = Duration::from_secs(3);
    let gop_duration = Duration::from_nanos(FRAMES_PER_GOP * FRAME_TICKS * 1_000 / 27);
    let max_allowed_buffer = target + gop_duration;
    let mut aligner = TsSpliceAligner::new(10 * 1024 * 1024, Duration::from_secs(10), Duration::from_secs(10), target);

    let base = Instant::now();
    // Member 1 streams GOPs 0..17 in real time, then bursts GOPs 18..20 at one instant.
    for i in 0..18 {
        let _ = aligner.push(join(&make_pcr_gop(i, 0, 0)), base + Duration::from_secs(i));
    }
    let m1_emit_time = base + Duration::from_secs(18);
    let mut initial_out = Bytes::new();
    for i in 18..=20 {
        initial_out = emitted(aligner.push(join(&make_pcr_gop(i, 0, 0)), m1_emit_time));
    }
    let initial_packets = packets(&initial_out);
    assert_eq!(initial_packets.len(), 27, "first member emits each GOP at once; the last burst GOP is GOP 20");

    let mut current_time = m1_emit_time;
    let initial_buffer = aligner.buffer_at(current_time);
    assert!(initial_buffer <= max_allowed_buffer);

    for switch_idx in 1..=3 {
        // Stream in real time for 5 s.
        for k in 1..=5 {
            current_time += Duration::from_secs(1);
            let out = aligner.push(join(&make_pcr_gop(20 + k, 0, 0)), current_time);
            let _ = emitted(out);
        }

        // 1 s gap before switch.
        current_time += Duration::from_secs(1);
        aligner.begin_member(current_time);

        // Next member bursts 20 GOPs.
        for i in 0..20 {
            let _ = aligner.push(join(&make_pcr_gop(i, 0, 0)), current_time + Duration::from_millis(50 * i));
        }
        current_time += Duration::from_millis(2050);
        let out = emitted(aligner.push(join(&make_pcr_gop(20, 0, 0)), current_time));
        assert!(!aligner.is_aligning());

        let out_packets = packets(&out);
        // Over the 1s gap + 2.05s hold, the buffer completely drains, so each switch emits the full 3s target.
        let (expected_packets, expected_buf) = (3 * 27, Duration::from_millis(2960));
        assert_eq!(out_packets.len(), expected_packets, "switch {switch_idx} emits exact expected GOP count");

        let buf = aligner.buffer_at(current_time);
        assert!(buf <= max_allowed_buffer, "switch {switch_idx} buffer {buf:?} exceeds limit {max_allowed_buffer:?}");
        assert_eq!(
            buf, expected_buf,
            "switch {switch_idx} buffer matches exact expected value derived from emitted GOPs"
        );
    }
}

#[test]
fn target_zero_switch_starts_at_first_rap() {
    let now = Instant::now();
    let mut aligner = TsSpliceAligner::new(1024 * 1024, Duration::from_secs(5), Duration::from_secs(5), Duration::ZERO);
    emitted(aligner.push(join(&[pat(0), video_pmt(0), pes(VIDEO_PID, true, false, &[&h264(5)])]), now));
    assert_eq!(aligner.buffer_at(now), Duration::ZERO);

    aligner.begin_member(now);
    // With trim_target == 0, switch uses FirstRap and starts at the very first RAP.
    let input = [video_cont(false), pat(0), video_pmt(0), pes(VIDEO_PID, true, false, &[&h264(5)])];
    let out = emitted(aligner.push(join(&input), now));
    let out_packets = packets(&out);
    assert_eq!(out_packets.len(), 3);
    assert_eq!(pid_of(out_packets[0]), 0);
    assert_eq!(pid_of(out_packets[1]), PMT_PID);
    assert_eq!(pid_of(out_packets[2]), VIDEO_PID);
}

#[test]
fn test_f3_4_switch_with_3s_buffer_and_2s_hold_evaluates_target_at_emit() {
    let target = Duration::from_secs(3);
    let mut aligner = TsSpliceAligner::new(10 * 1024 * 1024, Duration::from_secs(10), Duration::from_secs(10), target);

    let base = Instant::now();
    // First member streams GOPs 0..17 in real time, then bursts GOPs 18..20 at one instant
    // to establish a 3 s player buffer:
    for i in 0..18 {
        let _ = aligner.push(join(&make_pcr_gop(i, 0, 0)), base + Duration::from_secs(i));
    }
    let m1_emit_time = base + Duration::from_secs(18);
    let mut initial_out = Bytes::new();
    for i in 18..=20 {
        initial_out = emitted(aligner.push(join(&make_pcr_gop(i, 0, 0)), m1_emit_time));
    }
    assert_eq!(packets(&initial_out).len(), 27, "member 1 emits each GOP at once; the last burst GOP is GOP 20");

    let expected_buf = Duration::from_nanos(3 * FRAMES_PER_GOP * FRAME_TICKS * 1_000 / 27);
    assert_eq!(aligner.buffer_at(m1_emit_time), expected_buf);

    // Switch at switch_time = m1_emit_time. Buffer at switch is 3 s.
    let switch_time = m1_emit_time;
    aligner.begin_member(switch_time);
    assert!(aligner.is_aligning());

    // New member bursts 20 GOPs over 50 ms intervals.
    for i in 0..20 {
        let now = switch_time + Duration::from_millis(50 * i);
        let out = aligner.push(join(&make_pcr_gop(i, 0, 0)), now);
        assert!(matches!(out, SpliceOutput::Hold));
    }

    // Settle at switch_time + 1.96 s (hold duration is ~2 s):
    // Player drains 1.96 s from 3 s, leaving 1.04 s buffer remaining at emit.
    // Effective target at emit is 3 - 1.04 = 1.96 s.
    let settle_time = switch_time + Duration::from_millis(1960);
    let out = aligner.push(join(&make_pcr_gop(20, 0, 0)), settle_time);
    assert!(!aligner.is_aligning());

    let out = emitted(out);
    let out_packets = packets(&out);

    // Target 1.96 s behind GOP 20 (newest PCR ~20.96 s) is 19.0 s -> starts at GOP 19 (at 18.96 s).
    // It emits GOPs 19 and 20 (exact GOP: 2 GOPs = 54 packets).
    assert_eq!(out_packets.len(), 2 * 27, "effective target at emit is 1.96s (3s - 1.04s): starts at GOP 19 (2 GOPs)");
    assert_eq!(pid_of(out_packets[0]), 0);
    assert_eq!(pid_of(out_packets[1]), PMT_PID);
    assert_eq!(pid_of(out_packets[2]), VIDEO_PID);
}

#[test]
fn switch_buffer_drains_from_the_switch_not_from_the_first_packet() {
    let target = Duration::from_secs(3);
    let mut aligner = TsSpliceAligner::new(10 * 1024 * 1024, Duration::from_secs(10), Duration::from_secs(10), target);
    let base = Instant::now();
    // First member streams GOPs 0..17 in real time, then bursts GOPs 18..20 at one instant.
    for i in 0..18 {
        let _ = aligner.push(join(&make_pcr_gop(i, 0, 0)), base + Duration::from_secs(i));
    }
    let switch_time = base + Duration::from_secs(18);
    for i in 18..=20 {
        let _ = emitted(aligner.push(join(&make_pcr_gop(i, 0, 0)), switch_time));
    }
    aligner.begin_member(switch_time);

    // The new member's first bytes arrive 1.5 s after the switch (member open time).
    let first_packet = switch_time + Duration::from_millis(1500);
    for i in 0..20 {
        let out = aligner.push(join(&make_pcr_gop(i, 0, 0)), first_packet + Duration::from_millis(50 * i));
        assert!(matches!(out, SpliceOutput::Hold));
    }
    // Emit 3.46 s after the switch: the 3 s player buffer is drained, so the full 3 s target applies
    // and the member starts at GOP 18 (GOPs 18 to 20).
    let out = emitted(aligner.push(join(&make_pcr_gop(20, 0, 0)), first_packet + Duration::from_millis(1960)));
    assert_eq!(packets(&out).len(), 3 * 27, "buffer drained since the switch: start 3 s behind at GOP 18");
}

fn make_pcr_gop_4s(gop_idx: u64, pat_version: u8, pcr_start_ticks: u64) -> Vec<Vec<u8>> {
    let frames_per_gop = 100;
    let mut gop = Vec::with_capacity(102);
    gop.push(pat(pat_version));
    gop.push(video_pmt(0));
    let gop_base_pcr = pcr_start_ticks.wrapping_add(gop_idx * frames_per_gop * FRAME_TICKS);
    gop.push(pes_with_pcr(VIDEO_PID, true, gop_base_pcr, &[&h264(5)]));
    for frame in 1..frames_per_gop {
        let frame_pcr = gop_base_pcr.wrapping_add(frame * FRAME_TICKS);
        gop.push(pes_with_pcr(VIDEO_PID, false, frame_pcr, &[&h264(1)]));
    }
    gop
}

#[test]
fn five_switches_with_4s_gop_keep_buffer_bounded_and_non_growing() {
    let target = Duration::from_secs(3);
    let mut aligner = TsSpliceAligner::new(10 * 1024 * 1024, Duration::from_secs(10), Duration::from_secs(10), target);
    let base = Instant::now();
    let one_frame = Duration::from_millis(40);
    let max_allowed_buffer = target + super::live_edge::FRESH_RAP_SLACK + one_frame;

    // Member 1 streams GOPs 0..2 in real time, then bursts GOP 3 and the head of GOP 4 at one
    // instant: after the drained buffer, the emitted media is GOP 3 plus 7 frames (4280 ms).
    for i in 0..3 {
        let _ = emitted(aligner.push(join(&make_pcr_gop_4s(i, 0, 0)), base + Duration::from_secs(4 * i)));
    }
    let m1_emit_time = base + Duration::from_secs(12);
    let _ = emitted(aligner.push(join(&make_pcr_gop_4s(3, 0, 0)), m1_emit_time));
    let m1_gop4 = make_pcr_gop_4s(4, 0, 0);
    let _ = emitted(aligner.push(join(&m1_gop4[..9]), m1_emit_time));
    assert!(!aligner.is_aligning());

    let mut current_time = m1_emit_time;
    let initial_buf = aligner.buffer_at(current_time);
    assert_eq!(initial_buf, Duration::from_millis(4280));

    let mut prev_switch_buf = initial_buf;

    // Five switches in a row:
    for switch_idx in 1..=5 {
        // Switch to next member:
        let buf_at_switch = aligner.buffer_at(current_time);
        assert_eq!(buf_at_switch, Duration::from_millis(4280));

        aligner.begin_member(current_time);
        assert!(aligner.is_aligning());

        // Next member bursts 3 GOPs (each 4s) over 150 ms (media reaches 12.0s):
        for i in 0..3 {
            let _ = aligner.push(join(&make_pcr_gop_4s(i, 0, 0)), current_time + Duration::from_millis(50 * i));
        }
        // At 150 ms, burst ends with GOP 3's keyframe at 12.0s plus 85 frames (media 15.4s):
        let gop3 = make_pcr_gop_4s(3, 0, 0);
        let _ = aligner.push(join(&gop3[..88]), current_time + Duration::from_millis(150));

        // Real-time frames arrive from 150 ms to 550 ms (400 ms window) in 100 ms steps:
        for step in 1..=3 {
            let wall_ms = 150 + step * 100;
            let pcr_ms = 15_400 + step * 100;
            let pkt = pes_with_pcr(VIDEO_PID, false, pcr_ms * (PCR_HZ / 1000), &[&h264(1)]);
            let out = aligner.push(Bytes::from(pkt), current_time + Duration::from_millis(wall_ms));
            assert!(matches!(out, SpliceOutput::Hold));
        }

        // At 550 ms (400 ms since burst end), stream settles into real time.
        // But GOP 3 is at 12.0 s (span = 15.8 s - 12.0 s = 3.8 s > 500 ms). Aligner must hold!
        let pcr550 = 15_800 * (PCR_HZ / 1000);
        let pkt550 = pes_with_pcr(VIDEO_PID, false, pcr550, &[&h264(1)]);
        let out_settle = aligner.push(Bytes::from(pkt550), current_time + Duration::from_millis(550));
        assert!(matches!(out_settle, SpliceOutput::Hold), "switch {switch_idx} must hold after settle");

        // Real time continues: push at 650 ms (media 15.9 s):
        let pcr650 = 15_900 * (PCR_HZ / 1000);
        let pkt650 = pes_with_pcr(VIDEO_PID, false, pcr650, &[&h264(1)]);
        let out650 = aligner.push(Bytes::from(pkt650), current_time + Duration::from_millis(650));
        assert!(matches!(out650, SpliceOutput::Hold));

        // At 750 ms, GOP 4 arrives with keyframe at 16.0 s!
        let gop4 = make_pcr_gop_4s(4, 0, 0);
        let out_emit = emitted(aligner.push(join(&gop4[..3]), current_time + Duration::from_millis(750)));
        current_time += Duration::from_millis(750);
        assert!(!aligner.is_aligning(), "switch {switch_idx} emits when fresh GOP 4 arrives");

        let out_pkts = packets(&out_emit);
        assert_eq!(pid_of(out_pkts[0]), 0, "first emitted packet is PAT");
        assert_eq!(pid_of(out_pkts[1]), PMT_PID, "second packet is PMT");
        assert_eq!(pid_of(out_pkts[2]), VIDEO_PID, "third packet is keyframe");

        let buf_after_switch = aligner.buffer_at(current_time);
        assert!(
            buf_after_switch <= max_allowed_buffer,
            "switch {switch_idx} buffer {buf_after_switch:?} exceeds max allowed {max_allowed_buffer:?}"
        );
        assert!(
            buf_after_switch <= prev_switch_buf,
            "switch {switch_idx} buffer {buf_after_switch:?} grew from previous {prev_switch_buf:?}"
        );
        assert_eq!(
            buf_after_switch,
            Duration::from_millis(3530),
            "switch {switch_idx} buffer matches exact derived value"
        );
        prev_switch_buf = buf_after_switch;

        // Player streams 50 frames (2000 ms media) over 1250 ms wall time (25 ms per frame),
        // recovering 750 ms to restore the buffer to 4280 ms for the next switch.
        let mut stream_pcr_ticks = 16_000 * (PCR_HZ / 1000);
        for _ in 0..50 {
            current_time += Duration::from_millis(25);
            stream_pcr_ticks += 40 * (PCR_HZ / 1000);
            let pkt = pes_with_pcr(VIDEO_PID, false, stream_pcr_ticks, &[&h264(1)]);
            let _ = emitted(aligner.push(Bytes::from(pkt), current_time));
        }
    }
}

#[test]
fn pcr_clock_rejects_extension_above_299() {
    let mut clock = super::pcr_clock::PcrClock::new();
    let pid = 0x100;
    let pkt1 = pcr_packet_raw(pid, 1000, 299, false);
    let pcr1 = 1000 * 300 + 299;
    assert_eq!(clock.observe(crate::packet::TsPacket(&pkt1)), super::pcr_clock::PcrProgress::First { pcr: pcr1 });
    assert_eq!(clock.media_time(), Duration::ZERO);

    let pkt_invalid1 = pcr_packet_raw(pid, 1000, 300, false);
    assert_eq!(clock.observe(crate::packet::TsPacket(&pkt_invalid1)), super::pcr_clock::PcrProgress::None);
    assert_eq!(clock.media_time(), Duration::ZERO);

    let pkt_invalid2 = pcr_packet_raw(pid, 1000, 511, false);
    assert_eq!(clock.observe(crate::packet::TsPacket(&pkt_invalid2)), super::pcr_clock::PcrProgress::None);
    assert_eq!(clock.media_time(), Duration::ZERO);

    let pkt2 = pcr_packet_raw(pid, 1090, 299, false);
    assert_eq!(
        clock.observe(crate::packet::TsPacket(&pkt2)),
        super::pcr_clock::PcrProgress::Advance {
            delta: Duration::from_millis(1),
            media_time: Duration::from_millis(1),
        }
    );
    assert_eq!(clock.media_time(), Duration::from_millis(1));
}

#[test]
fn pcr_clock_discontinuity_flag_resets_timeline_on_small_delta() {
    let mut clock = super::pcr_clock::PcrClock::new();
    let pid = 0x100;
    let pkt1 = pcr_packet_raw(pid, 1000, 0, true);
    assert!(crate::packet::TsPacket(&pkt1).discontinuity());
    assert_eq!(clock.observe(crate::packet::TsPacket(&pkt1)), super::pcr_clock::PcrProgress::First { pcr: 300_000 });
    assert_eq!(clock.media_time(), Duration::ZERO);

    let pkt2 = pcr_packet_raw(pid, 1090, 0, false);
    assert!(!crate::packet::TsPacket(&pkt2).discontinuity());
    assert_eq!(
        clock.observe(crate::packet::TsPacket(&pkt2)),
        super::pcr_clock::PcrProgress::Advance {
            delta: Duration::from_millis(1),
            media_time: Duration::from_millis(1),
        }
    );
    assert_eq!(clock.media_time(), Duration::from_millis(1));

    let pkt3 = pcr_packet_raw(pid, 1180, 0, true);
    assert!(crate::packet::TsPacket(&pkt3).discontinuity());
    let pcr3 = 1180 * 300;
    assert_eq!(
        clock.observe(crate::packet::TsPacket(&pkt3)),
        super::pcr_clock::PcrProgress::Discontinuity { pcr: pcr3 }
    );
    assert_eq!(clock.media_time(), Duration::ZERO);

    let pkt4 = pcr_packet_raw(pid, 1270, 0, false);
    assert_eq!(
        clock.observe(crate::packet::TsPacket(&pkt4)),
        super::pcr_clock::PcrProgress::Advance {
            delta: Duration::from_millis(1),
            media_time: Duration::from_millis(1),
        }
    );
    assert_eq!(clock.media_time(), Duration::from_millis(1));
}

#[test]
fn aligner_two_program_non_video_pmt_does_not_qualify_video_keyframe() {
    let now = Instant::now();
    let mut aligner = switched_aligner(0, now);

    // Prime member with video PMT so video stream is selected
    let prime = join(&[two_program_pat(), video_pmt(0)]);
    assert!(matches!(aligner.push(prime, now), SpliceOutput::Hold));

    // Next chunk in member: PAT + non-video PMT + video keyframe must NOT qualify as RAP
    let non_video_chunk = join(&[two_program_pat(), radio_pmt(), pes(VIDEO_PID, true, false, &[&h264(5)])]);
    let out = aligner.push(non_video_chunk, now);
    assert!(matches!(out, SpliceOutput::Hold), "keyframe after non-video PMT must NOT produce a RAP");

    // Chunk with video PMT + video keyframe MUST qualify as RAP
    let video_chunk = join(&[two_program_pat(), video_pmt(0), pes(VIDEO_PID, true, false, &[&h264(5)])]);
    let out2 = emitted(aligner.push(video_chunk, now));
    let pkts = packets(&out2);
    assert_eq!(pid_of(pkts[0]), 0);
    assert_eq!(pid_of(pkts[1]), PMT_PID);
    assert_eq!(pid_of(pkts[2]), VIDEO_PID);
}

#[test]
fn poll_hold_at_floor_instant_emits_with_psi_rewrite() {
    let target = Duration::from_secs(3);
    let mut aligner = TsSpliceAligner::new(10 * 1024 * 1024, Duration::from_secs(10), Duration::from_secs(10), target);
    let base = Instant::now();

    // Member 1 streams GOPs 0..2 in real time, then bursts GOP 3 and the head of GOP 4 at one
    // instant: after the drained buffer, the emitted media is GOP 3 plus 7 frames (4280 ms).
    for i in 0..3 {
        let _ = emitted(aligner.push(join(&make_pcr_gop_4s(i, 0, 0)), base + Duration::from_secs(4 * i)));
    }
    let m1_emit_time = base + Duration::from_secs(12);
    let _ = emitted(aligner.push(join(&make_pcr_gop_4s(3, 0, 0)), m1_emit_time));
    let m1_gop4 = make_pcr_gop_4s(4, 0, 0);
    let _ = emitted(aligner.push(join(&m1_gop4[..9]), m1_emit_time));
    assert!(!aligner.is_aligning());

    let initial_buf = aligner.buffer_at(m1_emit_time);
    assert_eq!(initial_buf, Duration::from_millis(4280));

    // Switch to member 2 at m1_emit_time with 4280ms player buffer:
    let switch_time = m1_emit_time;
    aligner.begin_member(switch_time);
    assert!(aligner.is_aligning());

    // Floor instant: switch_time + (4280ms - 1000ms) = switch_time + 3280ms:
    let floor_instant = switch_time + Duration::from_millis(3280);

    // Member 2 bursts 3 GOPs (each 4s) over 150 ms (media reaches 12.0s):
    for i in 0..3 {
        let _ = aligner.push(join(&make_pcr_gop_4s(i, 0, 0)), switch_time + Duration::from_millis(50 * i));
    }

    // Real-time delivery every 100 ms after the burst ended at 150 ms, up to shortly before the floor instant.
    // The hold settles, but the chosen RAP (GOP 2 at 8 s) is not fresh, so it holds.
    for wall_ms in (250..=3250).step_by(100) {
        let pcr_ms = 12000 + (wall_ms - 150);
        let pkt = pes_with_pcr(VIDEO_PID, false, pcr_ms * (PCR_HZ / 1000), &[&h264(1)]);
        let out = aligner.push(Bytes::from(pkt), switch_time + Duration::from_millis(wall_ms));
        assert!(matches!(out, SpliceOutput::Hold), "holding at {wall_ms} ms");
    }

    // The upstream pauses. Before the floor instant the hold stays; the wake instant is the floor instant.
    let before_floor = switch_time + Duration::from_millis(3260);
    assert_eq!(aligner.hold_deadline(before_floor), Some(floor_instant));
    assert!(aligner.poll_hold(before_floor).is_none());
    assert!(aligner.is_aligning());

    // Poll at floor instant emits:
    let out = aligner.poll_hold(floor_instant);
    let emitted = out.expect("poll_hold at floor instant emits");
    assert!(!aligner.is_aligning(), "aligning ended");

    let out_packets = packets(&emitted);
    assert_eq!(section_version(out_packets[0]), 1, "PAT version continues after member 1's version 0");
    assert_eq!(section_version(out_packets[1]), 1, "PMT version continues after member 1's version 0");
    assert!(discontinuity(out_packets[2]), "first video packet has discontinuity flag set");
}

#[test]
fn payload_only_and_zero_af_len_packets_get_prepended_marker() {
    let now = Instant::now();
    let mut aligner = switched_aligner(0, now);
    let zero_af = ts_with_zero_adaptation_len(AUDIO_PID, true, &[1; 20]);
    let input = [
        pat(0),
        video_pmt(0),
        pes_with_pts_dts(VIDEO_PID, false, false, 450_000, None, None, &[&h264(5)]),
        zero_af,
        ts(AUDIO_PID, false, None, &[1; 20]),
    ];
    let out = emitted(aligner.push(join(&input), now));
    let out = packets(&out);
    assert_eq!(out.len(), 7);
    assert_eq!(out[2][3] & 0x30, 0x20);
    assert_eq!(out[2][4], 183);
    assert!(discontinuity(out[2]));
    assert_eq!((cc_of(out[2]), cc_of(out[3])), (0, 1));
    assert_eq!(out[4][3] & 0x30, 0x20);
    assert!(discontinuity(out[4]));
    assert_eq!((cc_of(out[4]), cc_of(out[5])), (15, 0));
    assert_eq!(out[5][4], 0, "following packet keeps its zero-length adaptation field");
    assert_eq!(cc_of(out[6]), 1);
    assert!(!discontinuity(out[6]));
}

#[test]
fn first_valid_pcr_after_non_pcr_packet_gets_discontinuity() {
    let now = Instant::now();
    let mut aligner = switched_aligner(0, now);
    let input = [
        pat(0),
        video_pmt(0),
        pes_with_pts_dts(VIDEO_PID, false, false, 450_000, None, None, &[&h264(5)]),
        pes_with_pts_dts(VIDEO_PID, false, false, 453_600, None, Some(450_000 * 300), &[&h264(1)]),
        pes_with_pts_dts(VIDEO_PID, false, false, 457_200, None, Some(453_600 * 300), &[&h264(1)]),
    ];
    let out = emitted(aligner.push(join(&input), now));
    let out = packets(&out);
    assert_eq!(out.len(), 6, "only the payload-only first packet gets a marker");
    assert!(discontinuity(out[4]), "first valid PCR packet gets discontinuity in place");
    assert!(!discontinuity(out[5]), "subsequent PCR packet does not");
}

#[test]
fn continuity_counters_continue_across_switch() {
    let now = Instant::now();
    let mut aligner = aligner();
    let null = TS_NULL_PACKET.to_vec();
    emitted(aligner.push(
        join(&[
            pat(0),
            video_pmt(0),
            pes(VIDEO_PID, true, false, &[&h264(5)]),
            ts(AUDIO_PID, true, None, &[1; 10]),
            null.clone(),
        ]),
        now,
    ));
    aligner.begin_member(now);
    let input = [
        pat(0),
        video_pmt(0),
        pes(VIDEO_PID, true, false, &[&h264(5)]),
        ts(AUDIO_PID, true, None, &[1; 10]),
        pcr_packet(VIDEO_PID, 27_000_000),
        video_cont(false),
        null.clone(),
        pat(0),
    ];
    let out = emitted(aligner.push(join(&input), now));
    let out = packets(&out);
    assert_eq!(out.len(), 9, "audio marker plus the eight input packets");
    assert_eq!(cc_of(out[0]), 1, "PAT CC continues");
    assert_eq!(cc_of(out[1]), 1, "PMT CC continues");
    assert_eq!(cc_of(out[2]), 1, "video CC continues");
    assert_eq!(pid_of(out[3]), AUDIO_PID);
    assert_eq!((cc_of(out[3]), cc_of(out[4])), (0, 1), "audio marker is the predecessor of the payload CC");
    assert_eq!(pid_of(out[5]), VIDEO_PID);
    assert_eq!(cc_of(out[5]), 1, "AF-only packet does not advance video CC");
    assert_eq!(cc_of(out[6]), 2, "next video payload packet advances CC");
    assert_eq!(out[7], &null[..], "NULL packet is untouched");
    assert_eq!(cc_of(out[8]), 2, "second PAT advances PAT CC");
}

#[test]
fn uniform_rebase_preserves_sync_and_prefixes() {
    let now = Instant::now();
    let mut aligner = aligner();
    emitted(aligner.push(
        join(&[
            pat(0),
            video_pmt(0),
            pes_with_pts_dts(VIDEO_PID, true, false, 9_000_000, Some(8_996_400), Some(8_996_400 * 300), &[&h264(5)]),
            pes_with_pts_dts(AUDIO_PID, false, false, 8_998_200, None, None, &[]),
        ]),
        now,
    ));
    aligner.begin_member(now);
    let input = [
        pat(0),
        video_pmt(0),
        pes_with_pts_dts(VIDEO_PID, true, false, 450_000, Some(446_400), Some(446_400 * 300), &[&h264(5)]),
        pes_with_pts_dts(AUDIO_PID, false, false, 448_200, None, None, &[]),
    ];
    let out = emitted(aligner.push(join(&input), now));
    let out = packets(&out);
    assert_eq!(out.len(), 5, "audio payload-only packet gets a marker");
    let video = out[2];
    assert_eq!(decode_pes_pts_dts(video), Some((9_007_200, Some(9_003_600))));
    assert_eq!(decode_pcr_of(video), Some(9_003_600 * 300));
    let audio = out[4];
    assert_eq!(decode_pes_pts_dts(audio), Some((9_005_400, None)));
    // Prefix nibbles are checked by decode_pes_pts_dts; also check them directly.
    let video_payload = if video[3] & 0x20 != 0 { 5 + usize::from(video[4]) } else { 4 };
    assert_eq!(video[video_payload + 9] >> 4, 0x03);
    assert_eq!(video[video_payload + 14] >> 4, 0x01);
    let audio_payload = 4;
    assert_eq!(audio[audio_payload + 9] >> 4, 0x02);
}

#[test]
fn rebase_wraps_with_delta_ts_ahead() {
    const MAX: u64 = 1 << 33;
    let now = Instant::now();
    let mut aligner = aligner();
    emitted(aligner.push(
        join(&[
            pat(0),
            video_pmt(0),
            pes_with_pts_dts(
                VIDEO_PID,
                true,
                false,
                MAX - 3_600,
                Some(MAX - 7_200),
                Some((MAX - 7_200) * 300),
                &[&h264(5)],
            ),
        ]),
        now,
    ));
    aligner.begin_member(now);
    let input = [
        pat(0),
        video_pmt(0),
        pes_with_pts_dts(VIDEO_PID, true, false, 5_400, Some(1_800), Some(1_800 * 300), &[&h264(5)]),
    ];
    let out = emitted(aligner.push(join(&input), now));
    let out = packets(&out);
    let video = out[2];
    assert_eq!(decode_pes_pts_dts(video), Some((3_600, Some(0))));
    assert_eq!(decode_pcr_of(video), Some(0));
}

#[test]
fn rebase_wraps_with_delta_pcr_ahead() {
    const MAX: u64 = 1 << 33;
    let now = Instant::now();
    let mut aligner = aligner();
    emitted(aligner.push(
        join(&[
            pat(0),
            video_pmt(0),
            pes_with_pts_dts(
                VIDEO_PID,
                true,
                false,
                MAX - 7_200,
                Some(MAX - 10_800),
                Some((MAX - 10_800) * 300),
                &[&h264(5)],
            ),
            pcr_packet(VIDEO_PID, (MAX - 3_600) * 300),
        ]),
        now,
    ));
    aligner.begin_member(now);
    let input = [
        pat(0),
        video_pmt(0),
        pes_with_pts_dts(VIDEO_PID, true, false, 10_800, Some(7_200), Some(7_200 * 300), &[&h264(5)]),
    ];
    let out = emitted(aligner.push(join(&input), now));
    let out = packets(&out);
    let video = out[2];
    assert_eq!(decode_pes_pts_dts(video), Some((3_600, Some(0))));
    assert_eq!(decode_pcr_of(video), Some(0));
}

#[test]
fn three_switches_keep_clocks_monotonic_and_cc_continuous() {
    let now = Instant::now();
    let mut aligner = aligner();
    let member = |video_pts: u64, video_dts: u64, audio_pts: u64| {
        vec![
            pat(0),
            video_pmt(0),
            pes_with_pts_dts(VIDEO_PID, true, false, video_pts, Some(video_dts), Some(video_dts * 300), &[&h264(5)]),
            pes_with_pts_dts(AUDIO_PID, false, false, audio_pts, None, None, &[]),
        ]
    };
    let first = emitted(aligner.push(join(&member(9_000_000, 8_996_400, 8_998_200)), now));
    assert_eq!(cc_of(packets(&first)[2]), 0);
    aligner.begin_member(now);
    let second = emitted(aligner.push(join(&member(450_000, 446_400, 448_200)), now));
    let second = packets(&second);
    assert_eq!(decode_pes_pts_dts(second[2]), Some((9_007_200, Some(9_003_600))));
    assert_eq!(cc_of(second[2]), 1);
    aligner.begin_member(now);
    let third = emitted(aligner.push(join(&member(93_600, 90_000, 91_800)), now));
    let third = packets(&third);
    assert_eq!(decode_pes_pts_dts(third[2]), Some((9_014_400, Some(9_010_800))));
    assert_eq!(decode_pcr_of(third[2]), Some(9_010_800 * 300));
    assert_eq!(cc_of(third[2]), 2);
    assert_eq!(cc_of(third[0]), 2, "PAT CC: member 1, 2, 3 are 0, 1, 2");
}

#[test]
fn invalid_pcr_ext_and_malformed_pes_pass_through() {
    let now = Instant::now();
    let mut aligner = aligner();
    emitted(aligner.push(
        join(&[
            pat(0),
            video_pmt(0),
            pes_with_pts_dts(VIDEO_PID, true, false, 9_000_000, Some(8_996_400), Some(8_996_400 * 300), &[&h264(5)]),
        ]),
        now,
    ));
    aligner.begin_member(now);
    let invalid_pcr = pcr_packet_raw(VIDEO_PID, 1_000, 300, false);
    let mut malformed = pes_with_pts_dts(VIDEO_PID, false, false, 460_000, None, None, &[&h264(1)]);
    // Clear a PTS marker bit in the payload-only packet (payload at 4, PTS field at 13..18).
    malformed[15] &= !1;
    let malformed_pts_bytes: Vec<u8> = malformed[13..18].to_vec();
    let input = [
        pat(0),
        video_pmt(0),
        pes_with_pts_dts(VIDEO_PID, true, false, 450_000, Some(446_400), Some(446_400 * 300), &[&h264(5)]),
        invalid_pcr.clone(),
        malformed,
    ];
    let out = emitted(aligner.push(join(&input), now));
    let out = packets(&out);
    assert_eq!(out.len(), 5);
    assert_eq!(&out[3][6..12], &invalid_pcr[6..12], "invalid PCR bytes are not rewritten");
    assert_eq!(decode_pes_pts_dts(out[4]), None);
    assert_eq!(&out[4][13..18], &malformed_pts_bytes[..], "malformed PTS bytes are not rewritten");
}

#[test]
fn member_without_timestamps_leaves_next_member_unrebased() {
    let now = Instant::now();
    let mut aligner = aligner();
    emitted(aligner.push(join(&[pat(0), video_pmt(0), video_cont(false)]), now));
    aligner.begin_member(now);
    let input = [
        pat(0),
        video_pmt(0),
        pes_with_pts_dts(VIDEO_PID, true, false, 450_000, Some(446_400), Some(446_400 * 300), &[&h264(5)]),
    ];
    let out = emitted(aligner.push(join(&input), now));
    let out = packets(&out);
    assert_eq!(decode_pes_pts_dts(out[2]), Some((450_000, Some(446_400))));
    assert_eq!(decode_pcr_of(out[2]), Some(446_400 * 300));
}

#[test]
fn rebase_rounds_up_pcr_with_nonzero_extension() {
    let now = Instant::now();
    let mut aligner = aligner();
    let m1_pcr = 9_000_000 * 300 + 299;
    emitted(aligner.push(join(&[pat(0), video_pmt(0), pcr_packet(VIDEO_PID, m1_pcr)]), now));
    aligner.begin_member(now);
    let m2_pcr = 450_000 * 300;
    let out = emitted(aligner.push(
        join(&[pat(0), video_pmt(0), pcr_packet(VIDEO_PID, m2_pcr), pes(VIDEO_PID, true, false, &[&h264(5)])]),
        now,
    ));
    let out = packets(&out);
    assert_eq!(decode_pcr_of(out[2]), Some((9_000_001 + 3_600) * 300));
}

#[test]
fn scrambled_and_non_pes_stream_id_packets_are_not_rewritten() {
    let now = Instant::now();
    let mut aligner = aligner();
    let m1 = [
        pat(0),
        video_pmt(0),
        pes_with_pts_dts(VIDEO_PID, true, false, 9_000_000, Some(8_996_400), Some(8_996_400 * 300), &[&h264(5)]),
    ];
    emitted(aligner.push(join(&m1), now));
    aligner.begin_member(now);

    let mut scrambled =
        pes_with_pts_dts(VIDEO_PID, true, false, 450_000, Some(446_400), Some(446_400 * 300), &[&h264(5)]);
    scrambled[3] |= 0x80; // TS scrambling_control = 10
    let s_pes = 5 + usize::from(scrambled[4]);
    let scrambled_pts = scrambled[s_pes + 9..s_pes + 14].to_vec();

    let mut non_pes = pes_with_pts_dts(VIDEO_PID, true, false, 450_000, None, None, &[&h264(5)]);
    let n_pes = 5 + usize::from(non_pes[4]);
    non_pes[n_pes + 3] = 0xB9; // stream_id < 0xBC
    let non_pes_pts = non_pes[n_pes + 9..n_pes + 14].to_vec();

    let input = [
        pat(0),
        video_pmt(0),
        pes_with_pts_dts(VIDEO_PID, true, false, 500_000, Some(496_400), Some(496_400 * 300), &[&h264(5)]),
        scrambled,
        non_pes,
    ];
    let out = emitted(aligner.push(join(&input), now));
    let out = packets(&out);
    assert_eq!(out[3][s_pes + 9..s_pes + 14], scrambled_pts[..], "TS-scrambled packet PTS is not rewritten");
    assert_eq!(out[4][n_pes + 9..n_pes + 14], non_pes_pts[..], "stream_id < 0xBC is not rewritten");
}

fn pes_pts_header(stream_id: u8, pts_90khz: u64) -> Vec<u8> {
    let mut pts_bytes = crate::transport_stream_buffer::encode_timestamp(pts_90khz);
    pts_bytes[0] = (pts_bytes[0] & 0x0F) | 0x20;
    let mut header = vec![0x00, 0x00, 0x01, stream_id, 0x00, 0x00, 0x80, 0x80, 0x05];
    header.extend_from_slice(&pts_bytes);
    header
}

fn pes_pts_dts_header(stream_id: u8, pts_90khz: u64, dts_90khz: u64) -> Vec<u8> {
    let mut pts_bytes = crate::transport_stream_buffer::encode_timestamp(pts_90khz);
    pts_bytes[0] = (pts_bytes[0] & 0x0F) | 0x30;
    let mut dts_bytes = crate::transport_stream_buffer::encode_timestamp(dts_90khz);
    dts_bytes[0] = (dts_bytes[0] & 0x0F) | 0x10;
    let mut header = vec![0x00, 0x00, 0x01, stream_id, 0x00, 0x00, 0x80, 0xC0, 0x0A];
    header.extend_from_slice(&pts_bytes);
    header.extend_from_slice(&dts_bytes);
    header
}

fn split_pes_two_packets_with_flags(pid: u16, af_flags: u8, header: &[u8], split_at: usize) -> (Vec<u8>, Vec<u8>) {
    let (head, tail) = header.split_at(split_at);
    let mut cont_payload = tail.to_vec();
    cont_payload.extend_from_slice(&[0xAA, 0xBB, 0xCC, 0xDD]);
    (ts(pid, true, Some(af_flags), head), ts(pid, false, None, &cont_payload))
}

fn split_pes_two_packets(pid: u16, header: &[u8], split_at: usize) -> (Vec<u8>, Vec<u8>) {
    split_pes_two_packets_with_flags(pid, 0x00, header, split_at)
}

fn no_ts_video_rap() -> Vec<u8> {
    ts(VIDEO_PID, true, Some(0x40), &[0x00, 0x00, 0x01, 0xE0, 0x00, 0x00, 0x80, 0x00, 0x00])
}

fn payload_slice(packet: &[u8]) -> &[u8] {
    let offset = if packet[3] & 0x20 != 0 { 5 + usize::from(packet[4]) } else { 4 };
    &packet[offset..]
}

fn decode_split_pts(pkt1: &[u8], pkt2: &[u8]) -> u64 {
    let mut bytes = payload_slice(pkt1).to_vec();
    bytes.extend_from_slice(payload_slice(pkt2));
    assert_eq!(bytes[9] >> 4, 0x02, "PTS-only prefix nibble preserved");
    assert_eq!(bytes[9] & 1, 1);
    assert_eq!(bytes[11] & 1, 1);
    assert_eq!(bytes[13] & 1, 1);
    crate::transport_stream_buffer::decode_timestamp(&bytes[9..14])
}

fn decode_split_pts_dts(pkt1: &[u8], pkt2: &[u8]) -> (u64, u64) {
    let mut bytes = payload_slice(pkt1).to_vec();
    bytes.extend_from_slice(payload_slice(pkt2));
    assert_eq!(bytes[9] >> 4, 0x03, "PTS prefix nibble preserved");
    assert_eq!(bytes[14] >> 4, 0x01, "DTS prefix nibble preserved");
    assert_eq!(bytes[9] & 1, 1);
    assert_eq!(bytes[11] & 1, 1);
    assert_eq!(bytes[13] & 1, 1);
    assert_eq!(bytes[14] & 1, 1);
    assert_eq!(bytes[16] & 1, 1);
    assert_eq!(bytes[18] & 1, 1);
    (
        crate::transport_stream_buffer::decode_timestamp(&bytes[9..14]),
        crate::transport_stream_buffer::decode_timestamp(&bytes[14..19]),
    )
}

#[test]
fn split_audio_pes_header_in_single_push_is_rebased() {
    let now = Instant::now();
    let mut aligner = aligner();
    emitted(aligner.push(
        join(&[
            pat(0),
            video_pmt(0),
            pes_with_pts_dts(VIDEO_PID, true, false, 9_000_000, Some(8_996_400), Some(8_996_400 * 300), &[&h264(5)]),
            pes_with_pts_dts(AUDIO_PID, false, false, 8_998_200, None, None, &[]),
        ]),
        now,
    ));
    aligner.begin_member(now);
    let (audio_p1, audio_p2) = split_pes_two_packets(AUDIO_PID, &pes_pts_header(0xC0, 448_200), 11);
    let input = [
        pat(0),
        video_pmt(0),
        pes_with_pts_dts(VIDEO_PID, true, false, 450_000, Some(446_400), Some(446_400 * 300), &[&h264(5)]),
        audio_p1,
        audio_p2,
    ];
    let out = emitted(aligner.push(join(&input), now));
    let out = packets(&out);
    assert_eq!(out.len(), 5);
    assert_eq!(decode_pes_pts_dts(out[2]), Some((9_007_200, Some(9_003_600))));
    assert_eq!(decode_pcr_of(out[2]), Some(9_003_600 * 300));
    assert_eq!(decode_split_pts(out[3], out[4]), 9_005_400);
    assert!(discontinuity(out[3]));
    assert_eq!((cc_of(out[3]), cc_of(out[4])), (1, 2));
}

#[test]
fn split_audio_pes_header_across_pushes_is_retained_and_rebased() {
    let now = Instant::now();
    let mut aligner = aligner();
    emitted(aligner.push(
        join(&[
            pat(0),
            video_pmt(0),
            pes_with_pts_dts(VIDEO_PID, true, false, 9_000_000, Some(8_996_400), Some(8_996_400 * 300), &[&h264(5)]),
            pes_with_pts_dts(AUDIO_PID, false, false, 8_998_200, None, None, &[]),
        ]),
        now,
    ));
    aligner.begin_member(now);
    let (audio_p1, audio_p2) = split_pes_two_packets(AUDIO_PID, &pes_pts_header(0xC0, 448_200), 11);
    let push1 = emitted(aligner.push(
        join(&[
            pat(0),
            video_pmt(0),
            pes_with_pts_dts(VIDEO_PID, true, false, 450_000, Some(446_400), Some(446_400 * 300), &[&h264(5)]),
            audio_p1,
        ]),
        now,
    ));
    let push1_packets = packets(&push1);
    assert_eq!(push1_packets.len(), 3, "incomplete split audio packet is held back");
    assert_eq!(decode_pes_pts_dts(push1_packets[2]), Some((9_007_200, Some(9_003_600))));
    assert_eq!(decode_pcr_of(push1_packets[2]), Some(9_003_600 * 300));

    let push2 = emitted(aligner.push(join(&[audio_p2]), now));
    let push2_packets = packets(&push2);
    assert_eq!(push2_packets.len(), 2, "held audio start emits together with its continuation");
    assert_eq!(decode_split_pts(push2_packets[0], push2_packets[1]), 9_005_400);
    assert!(discontinuity(push2_packets[0]));
    assert_eq!((cc_of(push2_packets[0]), cc_of(push2_packets[1])), (1, 2));
}

#[test]
fn split_pts_dts_pes_header_across_pushes_resolves_pending_rebase() {
    let now = Instant::now();
    let mut aligner = aligner();
    emitted(aligner.push(
        join(&[
            pat(0),
            video_pmt(0),
            pes_with_pts_dts(VIDEO_PID, true, false, 9_000_000, Some(8_996_400), None, &[&h264(5)]),
        ]),
        now,
    ));
    aligner.begin_member(now);
    let (video_p1, video_p2) =
        split_pes_two_packets_with_flags(VIDEO_PID, 0x40, &pes_pts_dts_header(0xE0, 450_000, 446_400), 16);
    let push1 = emitted(aligner.push(join(&[pat(0), video_pmt(0), video_p1]), now));
    assert_eq!(packets(&push1).len(), 2, "PAT and PMT emit while split video start is held");

    let push2 = emitted(aligner.push(join(&[video_p2]), now));
    let push2_packets = packets(&push2);
    assert_eq!(push2_packets.len(), 2);
    assert_eq!(decode_split_pts_dts(push2_packets[0], push2_packets[1]), (9_007_200, 9_003_600));
    assert!(discontinuity(push2_packets[0]));
    assert_eq!((cc_of(push2_packets[0]), cc_of(push2_packets[1])), (1, 2));
}

#[test]
fn interleaved_split_pes_headers_across_pids_do_not_split_emitted_timestamp() {
    let now = Instant::now();
    let mut aligner = aligner();
    emitted(aligner.push(
        join(&[
            pat(0),
            video_pmt(0),
            pes_with_pts_dts(VIDEO_PID, true, false, 9_000_000, Some(8_996_400), None, &[&h264(5)]),
            pes_with_pts_dts(AUDIO_PID, false, false, 8_998_200, None, None, &[]),
        ]),
        now,
    ));
    aligner.begin_member(now);
    emitted(aligner.push(join(&[pat(0), video_pmt(0), no_ts_video_rap()]), now));
    let (video_p1, video_p2) = split_pes_two_packets(VIDEO_PID, &pes_pts_header(0xE0, 450_000), 11);
    let (audio_p1, audio_p2) = split_pes_two_packets(AUDIO_PID, &pes_pts_header(0xC0, 448_200), 11);

    let push1 = aligner.push(join(&[video_p1, audio_p1, video_p2]), now);
    assert!(matches!(push1, SpliceOutput::Hold), "all three packets held so split audio does not bisect video");

    let push2 = emitted(aligner.push(join(&[audio_p2]), now));
    let out = packets(&push2);
    assert_eq!(out.len(), 4);
    assert_eq!(pid_of(out[0]), VIDEO_PID);
    assert_eq!(pid_of(out[1]), AUDIO_PID);
    assert_eq!(pid_of(out[2]), VIDEO_PID);
    assert_eq!(pid_of(out[3]), AUDIO_PID);
    assert_eq!(decode_split_pts(out[0], out[2]), 9_005_400);
    assert_eq!(decode_split_pts(out[1], out[3]), 9_003_600);
}

#[test]
fn split_pes_header_in_first_member_updates_rebase_frontier() {
    let now = Instant::now();
    let mut aligner = aligner();
    let (audio_p1, audio_p2) = split_pes_two_packets(AUDIO_PID, &pes_pts_header(0xC0, 9_500_000), 11);
    emitted(aligner.push(
        join(&[
            pat(0),
            video_pmt(0),
            pes_with_pts_dts(VIDEO_PID, true, false, 9_000_000, None, None, &[&h264(5)]),
            audio_p1,
        ]),
        now,
    ));
    emitted(aligner.push(join(&[audio_p2]), now));

    aligner.begin_member(now);
    let out = emitted(aligner.push(
        join(&[pat(0), video_pmt(0), pes_with_pts_dts(VIDEO_PID, true, false, 450_000, None, None, &[&h264(5)])]),
        now,
    ));
    let out = packets(&out);
    assert_eq!(decode_pes_pts_dts(out[2]), Some((9_503_600, None)));
}

#[test]
fn incomplete_split_pes_header_flushes_on_finish_and_interrupted_pusi() {
    let now = Instant::now();
    let mut aligner = aligner();
    emitted(aligner.push(
        join(&[
            pat(0),
            video_pmt(0),
            pes_with_pts_dts(VIDEO_PID, true, false, 9_000_000, None, None, &[&h264(5)]),
            pes_with_pts_dts(AUDIO_PID, false, false, 8_998_200, None, None, &[]),
        ]),
        now,
    ));
    aligner.begin_member(now);
    emitted(aligner.push(join(&[pat(0), video_pmt(0), no_ts_video_rap()]), now));

    let (audio_p1, _) = split_pes_two_packets(AUDIO_PID, &pes_pts_header(0xC0, 448_200), 11);
    assert!(matches!(aligner.push(join(std::slice::from_ref(&audio_p1)), now), SpliceOutput::Hold));
    let interrupted =
        emitted(aligner.push(
            join(&[pat(0), video_pmt(0), pes_with_pts_dts(AUDIO_PID, false, false, 450_000, None, None, &[])]),
            now,
        ));
    let interrupted_packets = packets(&interrupted);
    assert_eq!(interrupted_packets.len(), 4, "interrupted audio start releases held packet");
    assert_eq!(pid_of(interrupted_packets[0]), AUDIO_PID);
    assert_eq!(decode_pes_pts_dts(interrupted_packets[3]), Some((9_003_600, None)));

    assert!(matches!(aligner.push(join(&[audio_p1]), now), SpliceOutput::Hold));
    let flushed = aligner.finish_at(now).expect("finish_at flushes remaining held packet");
    let flushed_packets = packets(&flushed);
    assert_eq!(flushed_packets.len(), 1);
    assert_eq!(pid_of(flushed_packets[0]), AUDIO_PID);
}
