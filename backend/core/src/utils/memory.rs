/// Returns unused heap arenas back to the OS under glibc.
///
/// No-op on non-glibc targets.
pub fn release_free_heap() {
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    {
        // SAFETY: `libc::malloc_trim(0)` is thread-safe in glibc and trims free
        // top-of-heap chunks across arenas without invalidating live allocations.
        let trimmed = unsafe { libc::malloc_trim(0) };
        log::debug!("allocator[malloc_trim] result={trimmed}");
    }
}

#[cfg(test)]
mod tests {
    use super::release_free_heap;

    #[test]
    fn release_free_heap_smoke_test() { release_free_heap(); }
}
