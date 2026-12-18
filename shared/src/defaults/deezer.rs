//! Deezer defaults: rate limit and miss-cache duration.

pub const DEFAULT_DEEZER_RATE_LIMIT_PER_SEC: u32 = 5;
pub const DEFAULT_DEEZER_CACHE_DAYS: u32 = 30;

pub const fn default_deezer_rate_limit_per_sec() -> u32 { DEFAULT_DEEZER_RATE_LIMIT_PER_SEC }
pub const fn default_deezer_cache_days() -> u32 { DEFAULT_DEEZER_CACHE_DAYS }
pub const fn is_default_deezer_rate_limit_per_sec(v: &u32) -> bool { *v == DEFAULT_DEEZER_RATE_LIMIT_PER_SEC }
pub const fn is_default_deezer_cache_days(v: &u32) -> bool { *v == DEFAULT_DEEZER_CACHE_DAYS }
