use shared::model::MusicLyricsLineDto;

/// How long a manual lyrics scroll suppresses auto-scroll.
pub const LYRIC_AUTOSCROLL_SUPPRESS_MS: i64 = 4000;

/// The playback position at which one synced line becomes active:
/// its start with the sidecar offset applied. A positive offset
/// moves the line earlier, matching LRC players.
pub fn adjusted_start_ms(start_ms: i64, offset_ms: i64) -> i64 { start_ms.saturating_sub(offset_ms) }

/// The synced line active at `position_ms`: the last line whose
/// adjusted start has been reached. Before the first line, on an
/// empty list, and for plain lines there is no active line.
pub fn synced_line_index(lines: &[MusicLyricsLineDto], position_ms: i64, offset_ms: i64) -> Option<usize> {
    let mut active = None;
    for (index, line) in lines.iter().enumerate() {
        if let Some(start_ms) = line.start_ms {
            if position_ms >= adjusted_start_ms(start_ms, offset_ms) {
                active = Some(index);
            }
        }
    }
    active
}

/// Whether auto-scroll may follow the active line. A user scroll
/// inside the suppress window blocks it; the window edge itself
/// lets scrolling resume.
pub fn should_autoscroll(last_user_scroll_ms: Option<i64>, now_ms: i64) -> bool {
    match last_user_scroll_ms {
        None => true,
        Some(last) => now_ms.saturating_sub(last) >= LYRIC_AUTOSCROLL_SUPPRESS_MS,
    }
}

/// Whether a scroll landing on the programmatic target belongs
/// to the auto-scroll itself, not to the user. Programmatic
/// scrolls must not start the manual-scroll suppression window.
pub fn is_programmatic_scroll(programmatic_top: Option<i32>, scroll_top: i32) -> bool {
    programmatic_top == Some(scroll_top)
}

/// The seek target in seconds for a clicked synced line, floored
/// at zero. Plain lines cannot seek.
pub fn lyric_seek_secs(start_ms: Option<i64>, offset_ms: i64) -> Option<f64> {
    start_ms.map(|start| adjusted_start_ms(start, offset_ms).max(0) as f64 / 1000.0)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn line(start_ms: Option<i64>) -> MusicLyricsLineDto {
        MusicLyricsLineDto { start_ms, value: format!("line {start_ms:?}") }
    }

    fn synced() -> Vec<MusicLyricsLineDto> { vec![line(Some(1000)), line(Some(2000)), line(Some(3000))] }

    #[test]
    fn synced_index_covers_before_first_exact_starts_and_after_last() {
        let lines = synced();
        assert_eq!(synced_line_index(&lines, 0, 0), None, "before the first line nothing is active");
        assert_eq!(synced_line_index(&lines, 999, 0), None);
        assert_eq!(synced_line_index(&lines, 1000, 0), Some(0), "exactly at a start activates that line");
        assert_eq!(synced_line_index(&lines, 1999, 0), Some(0));
        assert_eq!(synced_line_index(&lines, 2000, 0), Some(1));
        assert_eq!(synced_line_index(&lines, 3000, 0), Some(2));
        assert_eq!(synced_line_index(&lines, 99_999, 0), Some(2), "after the last start the last line stays");
        assert_eq!(synced_line_index(&[], 5000, 0), None, "no lines means no active line");
        assert_eq!(synced_line_index(&[line(None), line(None)], 5000, 0), None, "plain lines never activate");
    }

    #[test]
    fn synced_index_applies_the_offset_in_both_directions() {
        let lines = synced();
        assert_eq!(synced_line_index(&lines, 899, 100), None, "offset 100 moves the first line to 900");
        assert_eq!(synced_line_index(&lines, 900, 100), Some(0));
        assert_eq!(synced_line_index(&lines, 1900, 100), Some(1));
        assert_eq!(synced_line_index(&lines, 1499, -500), None, "offset -500 moves the first line to 1500");
        assert_eq!(synced_line_index(&lines, 1500, -500), Some(0));
        assert_eq!(adjusted_start_ms(1000, 100), 900);
        assert_eq!(adjusted_start_ms(1000, -500), 1500);
    }

    #[test]
    fn autoscroll_suppression_window_is_exact_at_its_edges() {
        assert!(should_autoscroll(None, 10_000), "never scrolled by hand");
        assert!(!should_autoscroll(Some(10_000), 10_000));
        assert!(!should_autoscroll(Some(10_000), 13_999), "3999 ms after scrolling still suppresses");
        assert!(should_autoscroll(Some(10_000), 14_000), "4000 ms after scrolling resumes");
        assert!(should_autoscroll(Some(10_000), 99_000));
    }

    #[test]
    fn only_a_scroll_landing_on_the_programmatic_target_counts_as_programmatic() {
        assert!(is_programmatic_scroll(Some(120), 120), "the self-triggered scroll lands on the set target");
        assert!(!is_programmatic_scroll(Some(120), 121), "a different position is a user scroll");
        assert!(!is_programmatic_scroll(None, 120), "no pending programmatic scroll means a user scroll");
    }

    #[test]
    fn lyric_seek_targets_apply_the_offset_and_floor_at_zero() {
        assert_eq!(lyric_seek_secs(Some(2000), 0), Some(2.0));
        assert_eq!(lyric_seek_secs(Some(2000), 100), Some(1.9));
        assert_eq!(lyric_seek_secs(Some(2000), -500), Some(2.5));
        assert_eq!(lyric_seek_secs(Some(100), 500), Some(0.0), "a line moved before zero seeks to the start");
        assert_eq!(lyric_seek_secs(None, 0), None, "plain lines cannot seek");
    }
}
