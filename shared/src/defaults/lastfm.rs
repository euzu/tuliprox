//! Last.fm defaults: miss-cache duration and biography language.

pub const DEFAULT_LASTFM_CACHE_DAYS: u32 = 30;
pub const DEFAULT_LASTFM_LANGUAGE: &str = "en";

pub const fn default_lastfm_cache_days() -> u32 { DEFAULT_LASTFM_CACHE_DAYS }
pub const fn is_default_lastfm_cache_days(v: &u32) -> bool { *v == DEFAULT_LASTFM_CACHE_DAYS }
pub fn default_lastfm_language() -> String { DEFAULT_LASTFM_LANGUAGE.to_string() }
pub fn is_default_lastfm_language(v: &String) -> bool { v == DEFAULT_LASTFM_LANGUAGE }
