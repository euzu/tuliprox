//! Channel numbering: lanes, sorting, stability and the daily re-layout.
//!
//! Channels number inside a lane — a pinned block for a team, league or sport,
//! or the default global range. Inside a lane the stability mode decides how
//! existing numbers behave: `compact` re-numbers by priority each run, while
//! `gap` and `strict` keep a held number and only place new channels. The
//! daily reset is the one pass that re-grids every channel.
//!
//! The previous assignment comes in as a parameter and the new one goes out;
//! persisting it belongs to the caller.

mod fingerprint;
mod lanes;
mod placement;

pub use fingerprint::settings_fingerprint;
pub use lanes::{
    is_racing_sport_label, keyword_is_valid, normalize_keyword, normalize_segments, team_pin_allowed, validate_pin,
    ChannelKey, ChannelKind, ChannelOrderMode, Lane, LaneResolver, NumberingPin, NumberingSettings, PinError, PinScope,
    PriorityScope, PriorityTeam, StabilityMode, DEFAULT_GAP_SIZE, DEFAULT_RANGE_START, DEFAULT_SORT_PRIORITY,
    MAX_CHANNEL, SEASON_TYPES,
};
pub use placement::{
    allocate, assign_numbers, first_free, lane_end, should_run_reset, sort_channels, NumberAssignment, NumberMove,
    NumberingChannel, NumberingOutcome, PreviousNumber,
};
