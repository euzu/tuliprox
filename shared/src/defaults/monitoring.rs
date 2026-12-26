//! Resource-monitoring defaults (warn/critical percentages, repeat interval).

pub fn default_warn_percent() -> f64 { 80.0 }
pub fn default_critical_percent() -> f64 { 95.0 }
pub fn default_repeat_interval_secs() -> u64 { 3600 }
pub fn default_expiry_warn_days() -> u32 { 3 }
pub fn is_default_expiry_warn_days(value: &u32) -> bool { *value == default_expiry_warn_days() }
pub fn default_expiry_days() -> u32 { 7 }
pub fn is_default_expiry_days(value: &u32) -> bool { *value == default_expiry_days() }
