//! `MusicBrainz` defaults: how long an album lookup is kept.

pub const DEFAULT_MUSICBRAINZ_CACHE_DAYS: u32 = 90;

pub const fn default_musicbrainz_cache_days() -> u32 { DEFAULT_MUSICBRAINZ_CACHE_DAYS }
pub const fn is_default_musicbrainz_cache_days(v: &u32) -> bool { *v == DEFAULT_MUSICBRAINZ_CACHE_DAYS }
