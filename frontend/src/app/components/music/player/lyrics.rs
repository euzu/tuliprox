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

/// How long one programmatic lyric scroll stays in flight at
/// most, counted from the set call. Smooth scrolling emits
/// intermediate offsets inside the window; the bound ends the
/// window even when no landing offset was ever observed.
pub const LYRIC_PROGRAMMATIC_SCROLL_MS: i64 = 1000;

/// The scroll offset a programmatic scroll can actually land
/// on: the requested target clamped to the maximum offset the
/// container allows, floored at zero.
pub fn clamped_scroll_target(target: i32, max_offset: i32) -> i32 { target.min(max_offset).max(0) }

/// One programmatic lyric scroll in flight. Scroll events
/// belong to it while it moves toward its target and at most
/// until the bound passes; once it landed on the target, the
/// next different offset is a user scroll again. Programmatic
/// scrolls must not start the manual-scroll suppression window.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProgrammaticScroll {
    target: i32,
    started_ms: i64,
    last_top: i32,
    landed: bool,
}

impl ProgrammaticScroll {
    /// Starts tracking at `now_ms` from the offset shown before
    /// the set call. A container already at the target counts
    /// as landed, so no later scroll rides on it.
    pub fn new(target: i32, shown_top: i32, now_ms: i64) -> Self {
        Self { target, started_ms: now_ms, last_top: shown_top, landed: shown_top == target }
    }

    /// The offset this scroll moves to.
    #[cfg(test)]
    pub const fn target(&self) -> i32 { self.target }

    /// Reports whether a scroll event at `scroll_top` belongs
    /// to this programmatic scroll.
    pub fn on_scroll(&mut self, scroll_top: i32, now_ms: i64) -> bool {
        if now_ms.saturating_sub(self.started_ms) > LYRIC_PROGRAMMATIC_SCROLL_MS {
            return false;
        }
        if self.landed && scroll_top != self.last_top {
            return false;
        }
        self.last_top = scroll_top;
        if scroll_top == self.target {
            self.landed = true;
        }
        true
    }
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
    fn a_programmatic_scroll_stays_programmatic_while_it_moves() {
        let mut tracker = ProgrammaticScroll::new(500, 0, 1000);
        assert!(tracker.on_scroll(120, 1016), "a smooth intermediate offset still belongs to the auto-scroll");
        assert!(tracker.on_scroll(320, 1032), "the next intermediate offset belongs to the auto-scroll");
        assert!(tracker.on_scroll(500, 1048), "the landing offset belongs to the auto-scroll");
        assert_eq!(tracker.target(), 500);
    }

    #[test]
    fn a_clamped_programmatic_target_counts_as_programmatic() {
        assert_eq!(clamped_scroll_target(900, 640), 640, "a target past the end clamps to the maximum offset");
        assert_eq!(clamped_scroll_target(300, 640), 300, "a reachable target stays");
        assert_eq!(clamped_scroll_target(-20, 640), 0, "a negative target floors at zero");
        let mut tracker = ProgrammaticScroll::new(clamped_scroll_target(900, 640), 0, 1000);
        assert!(tracker.on_scroll(640, 1016), "the clamped landing offset belongs to the auto-scroll");
    }

    #[test]
    fn a_scroll_after_the_programmatic_scroll_stopped_is_a_user_scroll() {
        let mut tracker = ProgrammaticScroll::new(500, 0, 1000);
        assert!(tracker.on_scroll(500, 1016));
        assert!(!tracker.on_scroll(560, 1400), "a new scroll after a quiet gap starts the suppression window again");
    }

    #[test]
    fn a_programmatic_scroll_expires_at_its_bound() {
        let mut tracker = ProgrammaticScroll::new(500, 0, 1000);
        assert!(tracker.on_scroll(120, 1100), "inside the bound the moving scroll is programmatic");
        assert!(tracker.on_scroll(200, 1999), "still inside the bound");
        assert!(!tracker.on_scroll(260, 2001), "past the one second bound a scroll is a user scroll");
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
