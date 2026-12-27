use crate::defaults::{
    default_interner_gc_interval_secs, default_interner_gc_min_pool_size, is_default_interner_gc_interval_secs,
    is_default_interner_gc_min_pool_size,
};

/// Background string interner garbage collection (`interner_gc:` in `config.yml`).
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct InternerGcConfigDto {
    #[serde(
        default = "default_interner_gc_interval_secs",
        skip_serializing_if = "is_default_interner_gc_interval_secs"
    )]
    pub interval_secs: u32,
    #[serde(
        default = "default_interner_gc_min_pool_size",
        skip_serializing_if = "is_default_interner_gc_min_pool_size"
    )]
    pub min_pool_size: u32,
}

impl Default for InternerGcConfigDto {
    fn default() -> Self {
        Self { interval_secs: default_interner_gc_interval_secs(), min_pool_size: default_interner_gc_min_pool_size() }
    }
}

/// Whether every field holds its default value, so the block is not written.
pub fn is_default_interner_gc_config(value: &InternerGcConfigDto) -> bool {
    value.interval_secs == default_interner_gc_interval_secs()
        && value.min_pool_size == default_interner_gc_min_pool_size()
}
