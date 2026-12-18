use shared::model::{MusicRadioNowPlayingDto, MusicRadioStationDto};

/// Interval of the now playing poll while a station plays.
pub const LIVE_POLL_INTERVAL_MS: i64 = 15_000;

/// The station a live playback belongs to, with the track it plays
/// at the last poll. The name feeds the album line of the player
/// bar and the media session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LiveStation {
    pub id: String,
    pub name: String,
    pub logo: Option<String>,
    pub now_playing: Option<MusicRadioNowPlayingDto>,
}

impl From<&MusicRadioStationDto> for LiveStation {
    fn from(station: &MusicRadioStationDto) -> Self {
        Self {
            id: station.id.clone(),
            name: station.name.clone(),
            logo: station.logo.clone(),
            now_playing: station.now_playing.clone(),
        }
    }
}

/// The initials of a station name for the generated logo tile,
/// shared with the generated cover initials.
pub fn station_initials(name: &str) -> String { super::super::model::generated_cover_initials(name) }

/// The title line of a live station: the now playing track as
/// `artist - title` when the playout covers now, else the name.
pub fn live_title(station: &LiveStation) -> String {
    match &station.now_playing {
        Some(now_playing) if !now_playing.artist.is_empty() => {
            format!("{} - {}", now_playing.artist, now_playing.title)
        }
        Some(now_playing) => now_playing.title.clone(),
        None => station.name.clone(),
    }
}

/// The live mode of the player engine. While a station plays,
/// seek, skip, preload, scrobble, now playing reports and queue
/// sync stay off; playing a track or stopping leaves the mode.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LiveMode {
    station: Option<LiveStation>,
    last_poll_ms: Option<i64>,
    poll_seq: u64,
    poll_in_flight: Option<u64>,
}

impl LiveMode {
    pub fn new() -> Self { Self::default() }

    /// Enters live mode for one station. The next poll is due at
    /// once, so the now playing title refreshes right away.
    pub fn enter(&mut self, station: LiveStation) {
        self.station = Some(station);
        self.last_poll_ms = None;
        self.poll_seq = self.poll_seq.wrapping_add(1);
        self.poll_in_flight = None;
    }

    /// Leaves live mode and restores the normal track behavior.
    pub fn leave(&mut self) {
        self.station = None;
        self.last_poll_ms = None;
        self.poll_seq = self.poll_seq.wrapping_add(1);
        self.poll_in_flight = None;
    }

    #[must_use]
    pub fn is_live(&self) -> bool { self.station.is_some() }

    #[must_use]
    pub fn station(&self) -> Option<&LiveStation> { self.station.as_ref() }

    /// Stores the now playing track of the live station. Marks the
    /// poll time, so the next poll waits a full interval.
    pub fn apply_poll(&mut self, station_id: &str, now_playing: Option<MusicRadioNowPlayingDto>, now_ms: i64) {
        if let Some(station) = self.station.as_mut().filter(|station| station.id == station_id) {
            station.now_playing = now_playing;
            self.last_poll_ms = Some(now_ms);
        }
    }

    /// Whether the now playing poll is due: a station plays, the
    /// tab is visible and the last poll is one interval ago. The
    /// first poll after entering is due at once.
    #[must_use]
    pub fn poll_due(&self, now_ms: i64, tab_visible: bool, playing: bool) -> bool {
        if !self.is_live() || !playing || !tab_visible || self.poll_in_flight.is_some() {
            return false;
        }
        self.last_poll_ms.is_none_or(|last| now_ms.saturating_sub(last) >= LIVE_POLL_INTERVAL_MS)
    }

    pub fn begin_poll(&mut self, now_ms: i64, tab_visible: bool, playing: bool) -> Option<(String, u64)> {
        if !self.poll_due(now_ms, tab_visible, playing) {
            return None;
        }
        let station_id = self.station.as_ref()?.id.clone();
        self.poll_seq = self.poll_seq.wrapping_add(1);
        self.poll_in_flight = Some(self.poll_seq);
        Some((station_id, self.poll_seq))
    }

    pub fn finish_poll(
        &mut self,
        seq: u64,
        station_id: &str,
        now_playing: Option<MusicRadioNowPlayingDto>,
        now_ms: i64,
    ) -> bool {
        if self.poll_in_flight != Some(seq) {
            return false;
        }
        self.poll_in_flight = None;
        self.apply_poll(station_id, now_playing, now_ms);
        true
    }

    pub fn cancel_poll(&mut self, seq: u64) {
        if self.poll_in_flight == Some(seq) {
            self.poll_in_flight = None;
        }
    }

    #[must_use]
    pub const fn allows_seek(&self) -> bool { self.station.is_none() }

    #[must_use]
    pub const fn allows_skip(&self) -> bool { self.station.is_none() }

    #[must_use]
    pub const fn allows_preload(&self) -> bool { self.station.is_none() }

    #[must_use]
    pub const fn allows_scrobble(&self) -> bool { self.station.is_none() }

    #[must_use]
    pub const fn allows_now_playing_report(&self) -> bool { self.station.is_none() }

    #[must_use]
    pub const fn allows_queue_sync(&self) -> bool { self.station.is_none() }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn station(id: &str, name: &str) -> LiveStation {
        LiveStation { id: id.to_string(), name: name.to_string(), logo: None, now_playing: None }
    }

    fn now_playing(title: &str) -> MusicRadioNowPlayingDto {
        MusicRadioNowPlayingDto {
            artist: "Artist".to_string(),
            title: title.to_string(),
            cover_url: None,
            started_at: 1_000,
            duration: 180_000,
        }
    }

    #[test]
    fn station_initials_cover_one_word_two_words_emoji_rtl_and_empty_names() {
        assert_eq!(station_initials("Jazz"), "J");
        assert_eq!(station_initials("jazz fusion"), "JF");
        assert_eq!(station_initials("  Jazz   Fusion Night  "), "JF");
        assert_eq!(station_initials("\u{1f3b7} Jazz"), "\u{1f3b7}J");
        assert_eq!(
            station_initials(
                "\u{627}\u{644}\u{645}\u{648}\u{633}\u{64a}\u{642}\u{649} \u{627}\u{644}\u{631}\u{648}\u{643}"
            ),
            "\u{627}\u{627}"
        );
        assert_eq!(station_initials(""), "?");
        assert_eq!(station_initials("   "), "?");
        assert_eq!(station_initials("a"), "A");
    }

    #[test]
    fn entering_a_station_disables_seek_skip_preload_scrobble_and_sync() {
        let mut mode = LiveMode::new();
        assert!(!mode.is_live());
        assert!(mode.allows_seek() && mode.allows_skip() && mode.allows_preload());
        assert!(mode.allows_scrobble() && mode.allows_now_playing_report() && mode.allows_queue_sync());

        mode.enter(station("radio::Jazz", "Jazz"));
        assert!(mode.is_live());
        assert_eq!(mode.station().map(|station| station.id.as_str()), Some("radio::Jazz"));
        assert!(!mode.allows_seek());
        assert!(!mode.allows_skip());
        assert!(!mode.allows_preload());
        assert!(!mode.allows_scrobble());
        assert!(!mode.allows_now_playing_report());
        assert!(!mode.allows_queue_sync());
    }

    #[test]
    fn playing_a_track_leaves_live_mode_and_a_new_station_reenters_it() {
        let mut mode = LiveMode::new();
        mode.enter(station("radio::Jazz", "Jazz"));
        mode.leave();
        assert!(!mode.is_live());
        assert_eq!(mode.station(), None);
        assert!(mode.allows_seek() && mode.allows_skip() && mode.allows_queue_sync());

        mode.enter(station("radio::Rock", "Rock"));
        assert!(mode.is_live());
        assert_eq!(mode.station().map(|station| station.name.as_str()), Some("Rock"));
        assert!(!mode.allows_seek() && !mode.allows_skip());

        mode.leave();
        assert!(!mode.is_live());
        assert!(mode.allows_preload() && mode.allows_scrobble());
    }

    #[test]
    fn poll_is_due_at_once_then_every_interval_while_visible_and_playing() {
        let mut mode = LiveMode::new();
        assert!(!mode.poll_due(0, true, true), "no station, no poll");

        mode.enter(station("radio::Jazz", "Jazz"));
        assert!(mode.poll_due(1_000, true, true), "first poll is due at once");
        assert!(!mode.poll_due(1_000, false, true), "hidden tab never polls");
        assert!(!mode.poll_due(1_000, true, false), "paused station never polls");

        mode.apply_poll("radio::Jazz", Some(now_playing("Blue in Green")), 1_000);
        assert_eq!(
            mode.station().and_then(|station| station.now_playing.as_ref()).map(|np| np.title.as_str()),
            Some("Blue in Green")
        );
        assert!(!mode.poll_due(1_000 + LIVE_POLL_INTERVAL_MS - 1, true, true));
        assert!(mode.poll_due(1_000 + LIVE_POLL_INTERVAL_MS, true, true));
        assert!(!mode.poll_due(1_000 + LIVE_POLL_INTERVAL_MS, false, true), "hidden at the due time still waits");
        assert!(mode.poll_due(1_000 + LIVE_POLL_INTERVAL_MS + 5_000, true, true), "visible again polls at once");
    }

    #[test]
    fn poll_of_another_station_never_overwrites_the_live_one() {
        let mut mode = LiveMode::new();
        mode.enter(station("radio::Jazz", "Jazz"));
        mode.apply_poll("radio::Rock", Some(now_playing("Other")), 5_000);
        assert_eq!(mode.station().and_then(|station| station.now_playing.as_ref()), None);
        assert!(mode.poll_due(5_000, true, true), "a foreign poll does not stamp the time");

        mode.apply_poll("radio::Jazz", Some(now_playing("Mine")), 5_000);
        assert_eq!(
            mode.station().and_then(|station| station.now_playing.as_ref()).map(|np| np.title.as_str()),
            Some("Mine")
        );

        mode.leave();
        assert!(!mode.poll_due(5_000 + LIVE_POLL_INTERVAL_MS, true, true));
    }

    #[test]
    fn live_poll_in_flight_fence_blocks_overlap_and_drops_stale_completion() {
        let mut mode = LiveMode::new();
        mode.enter(station("radio::Jazz", "Jazz"));
        let (id1, seq1) = mode.begin_poll(1_000, true, true).expect("first poll starts");
        assert_eq!(id1, "radio::Jazz");
        assert!(!mode.poll_due(16_000, true, true), "in-flight poll blocks overlapping poll");
        assert_eq!(mode.begin_poll(16_000, true, true), None);

        // Switching stations retires seq1 and lets the new station poll right away.
        mode.enter(station("radio::Rock", "Rock"));
        let (id2, seq2) = mode.begin_poll(17_000, true, true).expect("new station polls immediately");
        assert_eq!(id2, "radio::Rock");
        assert_ne!(seq1, seq2);

        // Late completion of seq1 must neither clear seq2 nor overwrite Rock.
        assert!(!mode.finish_poll(seq1, "radio::Rock", Some(now_playing("Stale")), 18_000));
        assert!(!mode.poll_due(18_000, true, true), "seq2 is still in flight");

        assert!(mode.finish_poll(seq2, "radio::Rock", Some(now_playing("Fresh")), 19_000));
        assert_eq!(mode.station().and_then(|s| s.now_playing.as_ref()).map(|np| np.title.as_str()), Some("Fresh"));
    }
}
